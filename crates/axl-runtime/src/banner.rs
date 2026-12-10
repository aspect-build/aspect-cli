//! The `Aspect CLI v<version>` identity line with the docs URL, in the theme's
//! `muted`, and the logo card a theme may show in its place.
//!
//! The line shows in two places: at the top of every `--help` screen and above
//! each `▸ Running …` task header at runtime, so users always know which CLI
//! they're holding and where to find docs, even when aspect is invoked through
//! a `tools/bazel` wrapper or a custom org alias. Both call sites render the
//! same string in the same color from here so the two can't drift. At runtime
//! the line reaches the console's `banner` slot, which a `Console` layout may
//! leave blank (see [`crate::console`]).
//!
//! The card ([`card`]) is the theme's logo (else the Aspect mark) with
//! `Aspect CLI`, the version, a theme's tagline and the docs and source links
//! beside it. The full-screen console opens on it (`theme.card`), and a theme
//! with `show_logo` prints it as the banner at the start of a run
//! ([`runtime_card`]), in the `banner` slot's `card`.

use std::sync::atomic::{AtomicBool, Ordering};

use aspect_telemetry::{cargo_pkg_short_version, is_debug_build};
use aspect_theme::{Palette, RESET};

use crate::ci::on_recognized_ci;
use crate::engine::cell_width as width;

/// Docs landing page advertised by the banner.
const DOCS_URL: &str = crate::links::CLI;

/// The CLI's source, the card's second link.
const GITHUB_URL: &str = "https://github.com/aspect-build/aspect-cli";

/// The card's art where the theme has no logo of its own: the Aspect logo in
/// quadrant blocks, `Aspect CLI` beside its first row and the links beside
/// its last two. Data alone, so another mark is a change here, such as the
/// 6-row one (`MARK_NAME_ROW = 1`, `MARK_LINK_ROWS = [3, 4]`):
///
/// ```text
///     ▄████▄
///    ████████
///   ▄▀██▀ ▄▄▄▄
/// ▄██▄▀    ████▄
/// ▀███████ ▄███▀
///  ▀█████ ████▀
/// ```
const MARK_ROWS: [&str; 4] = ["  ▗███▖  ", " ▖▜█▘▄▄▄ ", "▟█▖▘ ▝██▙", "▝███▛▟██▘"];
const MARK_NAME_ROW: usize = 0;
const MARK_LINK_ROWS: [usize; 2] = [2, 3];

/// The card's name, its version after it.
const CARD_NAME: &str = "Aspect CLI";

/// The card's links, `(label, url)`: each its URL after its label in the full
/// card, its label alone in the narrower one.
const CARD_LINKS: [(&str, &str); 2] = [("Docs", DOCS_URL), ("GitHub", GITHUB_URL)];

/// The cells between the art and what sits beside it.
const CARD_GAP: usize = 3;

/// Set once this process has printed the card as a banner ([`runtime_card`]),
/// so a process that ran a second task would print the line for it.
static CARD_SHOWN: AtomicBool = AtomicBool::new(false);

/// The banner line for `version`, e.g.
/// `Aspect CLI v1.2.3 — https://aspect.build/go/cli`, in `muted`.
///
/// A `-debug-` build is marked here too: it is slower and larger than the primary
/// binary, so a run that unexpectedly used one should be obvious from its output.
///
/// No trailing newline: callers place it within their own layout. Styled
/// in the process's theme ([`crate::theme::of_process`]).
pub fn line(version: &str) -> String {
    line_colored(version, Some(&crate::theme::of_process()))
}

/// [`line`], in `palette`'s `muted`, or plain with none.
///
/// Call sites that print the banner themselves (rather than handing it to clap,
/// which strips escapes by the rules [`crate::color`] follows) pass a palette
/// only when their stream takes color ([`crate::color::stdout_supports_color`]
/// for stdout, the console's color for the runtime banner), so a piped run
/// stays plain text.
pub fn line_colored(version: &str, palette: Option<&aspect_theme::Palette>) -> String {
    let debug = if is_debug_build() {
        " (debug build)"
    } else {
        ""
    };
    let body = format!("Aspect CLI v{version}{debug} — {DOCS_URL}");
    match palette {
        Some(p) => p.paint("muted", &body),
        None => body,
    }
}

/// The console's `banner` slot context: the built-in line whole, and its pieces
/// for a template that lays the line out itself, `highlight_style` being
/// `muted`; and `card`, the logo card's rows ([`runtime_card`]), empty where
/// the banner is the line. `palette` is the run's theme when the console
/// colors, as for the header and verdict, so the style is left out wherever
/// they print plain.
pub fn console_context(
    palette: Option<&aspect_theme::Palette>,
    card: Option<Vec<String>>,
) -> minijinja::Value {
    let highlight_style = palette.map(|p| p.sgr("muted")).unwrap_or_default();
    let highlight_reset = if highlight_style.is_empty() {
        ""
    } else {
        aspect_theme::RESET
    };
    minijinja::context! {
        line => line_colored(&cargo_pkg_short_version(), palette),
        version => cargo_pkg_short_version(),
        debug_build => is_debug_build(),
        docs_url => DOCS_URL,
        highlight_style => highlight_style,
        highlight_reset => highlight_reset,
        card => card.unwrap_or_default(),
    }
}

/// What marks a debug build on a line-mode card ([`card`]), as the line
/// marks it.
const DEBUG_NOTE: &str = "(debug build)";

/// How a card is drawn ([`card`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// Lines in a log or on a terminal: plain where there is no colour, and
    /// a link an OSC 8 one only where the terminal is known to open them
    /// ([`Palette::hyperlinks`]). Without OSC 8 each URL is written whole,
    /// `https://` and all, so a terminal or log viewer that links URLs it
    /// finds can open it, and the narrower card shows the docs URL in place
    /// of `Docs · GitHub`, which nothing could open.
    Lines,
    /// A full-screen console, which draws regardless: links always OSC 8,
    /// the name bold and the links underlined where the palette writes no
    /// SGR, and every styled run closed by a reset, as its rows are fitted
    /// to the screen.
    Screen,
}

/// The logo card `cols` wide, a row for each of the art's rows, or None
/// where it is too narrow for the art with the name and version, or the
/// narrower card's links, beside it: the theme's logo (else the Aspect mark
/// in `accent`) with `Aspect CLI` (`strong`) and `v<version>` (`muted`)
/// beside its `name_row`; the docs and the source beside its `link_rows`,
/// each label (`muted`) then its URL as a link (`link`), where the full card
/// fits, else `Docs · GitHub` as links (the docs URL alone where there is
/// no OSC 8, [`Surface::Lines`]) beside the first link row; and beside its
/// first row taking neither, in `muted`, a logo's tagline and, with
/// `debug_build`, [`DEBUG_NOTE`], the tagline left out where both do not fit
/// and each where it does not fit whole. Each row is a space, the art's row,
/// then what sits beside it [`CARD_GAP`] cells on; nothing pads a row out to
/// `cols`. `colored` is whether the stream takes colour: without it, no
/// role is styled and a logo's rows are plain.
pub fn card(
    palette: &Palette,
    colored: bool,
    surface: Surface,
    cols: usize,
    version: &str,
    debug_build: bool,
) -> Option<Vec<String>> {
    let screen = surface == Surface::Screen;
    let sgr = |role: &str| {
        if colored {
            palette.sgr(role)
        } else {
            String::new()
        }
    };
    let styled = |open: String, text: &str| {
        if open.is_empty() && !screen {
            text.to_string()
        } else {
            format!("{open}{text}{RESET}")
        }
    };
    let or_attr = |open: String, attr: &str| {
        if open.is_empty() && screen {
            attr.to_string()
        } else {
            open
        }
    };
    let osc8 = screen || (colored && palette.hyperlinks());
    let linked = |url: &str, text: &str| {
        let text = if osc8 {
            format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
        } else {
            text.to_string()
        };
        styled(or_attr(sgr("link"), "\x1b[4m"), &text)
    };
    let (rows, drawn, name_row, link_rows, tagline): (Vec<String>, Vec<String>, _, _, &str) =
        match &palette.theme().logo {
            Some(logo) => (
                logo.rows.clone(),
                match palette.logo() {
                    Some(drawn) if colored => drawn.to_vec(),
                    _ => logo.rows.clone(),
                },
                logo.name_row,
                logo.link_rows,
                &logo.tagline,
            ),
            None => (
                MARK_ROWS.map(str::to_string).to_vec(),
                MARK_ROWS.map(|r| styled(sgr("accent"), r)).to_vec(),
                MARK_NAME_ROW,
                MARK_LINK_ROWS,
                "",
            ),
        };
    let version = format!("v{version}");
    let lead = 1 + rows.iter().map(|r| width(r)).max().unwrap_or(0) + CARD_GAP;
    let label_cells = CARD_LINKS.iter().map(|(l, _)| width(l)).max().unwrap_or(0) + 2;
    let named = width(CARD_NAME) + 2 + width(&version);
    let shown = |url: &str| match osc8 {
        true => url.trim_start_matches("https://").to_string(),
        false => url.to_string(),
    };
    let full = lead
        + named.max(
            label_cells
                + CARD_LINKS
                    .iter()
                    .map(|(_, u)| width(&shown(u)))
                    .max()
                    .unwrap_or(0),
        );
    let labels: Vec<&str> = CARD_LINKS.iter().map(|(l, _)| *l).collect();
    let words_cells = match osc8 {
        true => width(&labels.join(" · ")),
        false => width(&shown(DOCS_URL)),
    };
    if cols < lead + named.max(words_cells) {
        return None;
    }
    let name = format!(
        "{}  {}",
        styled(or_attr(sgr("strong"), "\x1b[1m"), CARD_NAME),
        styled(sgr("muted"), &version)
    );
    let mut beside = std::collections::BTreeMap::new();
    beside.insert(name_row, name);
    if cols >= full {
        for (at, (label, url)) in link_rows.iter().zip(CARD_LINKS) {
            let pad = " ".repeat(label_cells - width(label));
            beside.insert(
                *at,
                format!(
                    "{}{pad}{}",
                    styled(sgr("muted"), label),
                    linked(url, &shown(url))
                ),
            );
        }
    } else if osc8 {
        let words: Vec<String> = CARD_LINKS.iter().map(|(l, u)| linked(u, l)).collect();
        beside.insert(link_rows[0], words.join(&styled(sgr("muted"), " · ")));
    } else {
        beside.insert(link_rows[0], linked(DOCS_URL, &shown(DOCS_URL)));
    }
    let mut notes: Vec<&str> = [tagline, if debug_build { DEBUG_NOTE } else { "" }]
        .into_iter()
        .filter(|n| !n.is_empty())
        .collect();
    while !notes.is_empty() && lead + width(&notes.join("  ")) > cols {
        notes.remove(0);
    }
    let free = (0..rows.len()).find(|at| *at != name_row && !link_rows.contains(at));
    if let Some(at) = free.filter(|_| !notes.is_empty()) {
        beside.insert(at, styled(sgr("muted"), &notes.join("  ")));
    }
    Some(
        rows.iter()
            .zip(drawn)
            .enumerate()
            .map(|(at, (row, drawn))| match beside.remove(&at) {
                Some(text) => format!(" {drawn}{}{text}", " ".repeat(lead - 1 - width(row))),
                None => format!(" {drawn}"),
            })
            .collect(),
    )
}

/// What decides whether a banner is the logo card ([`CardGate::shows`]).
#[derive(Debug, Clone, Copy)]
struct CardGate<'a> {
    /// Whether the banner prints at all ([`show_runtime_banner`]).
    banner: bool,
    /// Whether a coding agent runs the CLI.
    coding_agent: bool,
    /// The console's preset.
    preset: &'a str,
    /// Whether the run writes for a program (`--output=json`, a protocol on
    /// stdout).
    machine_output: bool,
    /// Whether the TUI shows the run (a bridged child, or one it gave the
    /// terminal to).
    in_tui: bool,
    /// The theme's `show_logo`, after the settings that override it.
    show_logo: bool,
}

impl CardGate<'_> {
    /// Whether the banner is the card: it prints, the theme asks for the
    /// card, the preset is one for a person reading a log (`full` or
    /// `emoji`), and no coding agent, program or TUI reads it.
    fn shows(&self) -> bool {
        self.banner
            && self.show_logo
            && !self.coding_agent
            && !self.machine_output
            && !self.in_tui
            && matches!(self.preset, "full" | "emoji")
    }

    /// What `draw` gives where the banner is the card and `shown` says no
    /// card has printed yet, which it then says; else None.
    fn take(
        &self,
        shown: &AtomicBool,
        draw: impl FnOnce() -> Option<Vec<String>>,
    ) -> Option<Vec<String>> {
        if !self.shows() || shown.load(Ordering::SeqCst) {
            return None;
        }
        let card = draw()?;
        (!shown.swap(true, Ordering::SeqCst)).then_some(card)
    }
}

/// The logo card that the first banner of this process prints in place of
/// the line, or None for the line: where the banner prints
/// ([`show_runtime_banner`]), the theme's `show_logo` is on, the console's
/// `preset` is `full` or `emoji`, the run writes for no program
/// (`machine_output`), and neither a coding agent nor the TUI runs it. Once
/// a card has printed, any later banner of the process is the line. The
/// card fits the terminal's width, the line where it is narrower than the
/// card's narrowest form; on CI, which has no width to read, it is the full
/// card. A debug build says so beside it, as the line does.
pub fn runtime_card(
    palette: &Palette,
    colored: bool,
    preset: &str,
    coding_agent: bool,
    machine_output: bool,
) -> Option<Vec<String>> {
    let gate = CardGate {
        banner: show_runtime_banner(),
        coding_agent,
        preset,
        machine_output,
        in_tui: crate::engine::bridge::display().is_some(),
        show_logo: palette.theme().show_logo,
    };
    gate.take(&CARD_SHOWN, || {
        let cols = match on_recognized_ci() {
            true => usize::MAX,
            false => crate::engine::terminal_size().map_or(usize::MAX, |(cols, _)| cols as usize),
        };
        card(
            palette,
            colored,
            Surface::Lines,
            cols,
            &cargo_pkg_short_version(),
            is_debug_build(),
        )
    })
}

/// Whether to print the banner above a runtime task header.
///
/// Shown only on an interactive TTY or a recognized CI host — never when
/// stderr is piped to a non-CI consumer (e.g. a script parsing task output) —
/// and suppressible everywhere via `ASPECT_CLI_NO_BANNER`.
///
/// (The `--help` banner is not gated this way: `--help` is an explicit request
/// for output, so it always prints.)
pub fn show_runtime_banner() -> bool {
    show_runtime_banner_from(
        crate::engine::stderr_is_terminal(),
        on_recognized_ci(),
        std::env::var_os("ASPECT_CLI_NO_BANNER").is_some(),
    )
}

/// Pure core of [`show_runtime_banner`], parameterized over its inputs so the
/// gating is testable without a real TTY or process env.
fn show_runtime_banner_from(stderr_is_tty: bool, on_ci: bool, no_banner_set: bool) -> bool {
    (stderr_is_tty || on_ci) && !no_banner_set
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUTED: &str = "\x1b[38;5;247m";
    const RESET: &str = aspect_theme::RESET;

    fn dark() -> aspect_theme::Palette {
        aspect_theme::Palette::aspect_dark(aspect_theme::Depth::Ansi256)
    }

    #[test]
    fn the_console_context_follows_color() {
        let plain = console_context(None, None);
        assert_eq!(plain.get_attr("highlight_style").unwrap().to_string(), "");
        assert_eq!(plain.get_attr("highlight_reset").unwrap().to_string(), "");
        assert!(!plain.get_attr("line").unwrap().to_string().contains('\x1b'));
        let muted = console_context(Some(&dark()), None);
        assert_eq!(
            muted.get_attr("highlight_style").unwrap().to_string(),
            MUTED
        );
        assert!(
            muted
                .get_attr("line")
                .unwrap()
                .to_string()
                .starts_with(MUTED)
        );
    }

    #[test]
    fn line_renders_muted_version_and_docs_url() {
        let s = line_colored("9.9.9", Some(&dark()));
        // Tests build with debug assertions on, so the marker is expected here; the
        // release binary renders the same line without it.
        let debug = if is_debug_build() {
            " (debug build)"
        } else {
            ""
        };
        assert_eq!(
            s,
            format!("{MUTED}Aspect CLI v9.9.9{debug} — {DOCS_URL}{RESET}")
        );
        assert!(s.starts_with(MUTED) && s.ends_with(RESET));
    }

    #[test]
    fn line_colored_drops_the_style_when_uncolored() {
        let plain = line_colored("9.9.9", None);
        assert!(!plain.contains('\x1b'), "no escapes when uncolored");
        assert!(plain.starts_with("Aspect CLI v9.9.9"));
        assert_eq!(line("9.9.9"), plain, "a unit test's process theme is plain");
    }

    #[test]
    fn line_marks_debug_builds() {
        assert_eq!(line("9.9.9").contains("(debug build)"), is_debug_build());
    }

    #[test]
    fn runtime_banner_shows_on_tty_or_ci_unless_suppressed() {
        // Shown on an interactive TTY or a recognized CI host…
        assert!(show_runtime_banner_from(true, false, false));
        assert!(show_runtime_banner_from(false, true, false));
        assert!(show_runtime_banner_from(true, true, false));

        // …but NOT when stderr is piped to a non-CI consumer (a scripted/piped
        // run must not get an extra line).
        assert!(!show_runtime_banner_from(false, false, false));

        // ASPECT_CLI_NO_BANNER suppresses it on every surface.
        assert!(!show_runtime_banner_from(true, false, true));
        assert!(!show_runtime_banner_from(false, true, true));
        assert!(!show_runtime_banner_from(false, false, true));
    }

    /// What a card draws without its escapes.
    fn plain(rows: &[String]) -> Vec<String> {
        rows.iter()
            .map(|r| {
                let mut out = String::new();
                let mut rest = r.as_str();
                while let Some(at) = rest.find('\x1b') {
                    out.push_str(&rest[..at]);
                    let after = &rest[at + 1..];
                    let end = match after.chars().next() {
                        Some('[') => after.find('m').map_or(after.len(), |m| m + 1),
                        Some(']') => after.find("\x1b\\").map_or(after.len(), |e| e + 2),
                        _ => 0,
                    };
                    rest = &after[end..];
                }
                out.push_str(rest);
                out.trim_end().to_string()
            })
            .collect()
    }

    /// A palette at 256 colours whose terminal opens OSC 8 links.
    fn linking() -> Palette {
        Palette::new(
            aspect_theme::Theme::aspect_dark(),
            Some(aspect_theme::Depth::Ansi256),
            true,
        )
    }

    /// With OSC 8 (a terminal known to open it, or a full screen) the full
    /// card from 55 columns (the mark, a gap, the longest link's text with
    /// its label), the links as words beside the mark down to 35 (the name
    /// and version beside it), none below. Without OSC 8 each URL is
    /// written whole: the full card from 63 columns, the docs URL alone
    /// down to 40, none below. No width at all is the full card. A longer
    /// version needs more.
    #[test]
    fn the_card_has_three_widths() {
        let osc8 = linking();
        let with =
            |cols| card(&osc8, true, Surface::Lines, cols, "2026.48.3", false).map(|r| plain(&r));
        let full = [
            "   ▗███▖     Aspect CLI  v2026.48.3",
            "  ▖▜█▘▄▄▄",
            " ▟█▖▘ ▝██▙   Docs    aspect.build/go/cli",
            " ▝███▛▟██▘   GitHub  github.com/aspect-build/aspect-cli",
        ];
        for cols in [55, 80, usize::MAX] {
            assert_eq!(with(cols).unwrap(), full, "{cols}");
        }
        for cols in [35, 54] {
            assert_eq!(
                with(cols).unwrap(),
                [
                    "   ▗███▖     Aspect CLI  v2026.48.3",
                    "  ▖▜█▘▄▄▄",
                    " ▟█▖▘ ▝██▙   Docs · GitHub",
                    " ▝███▛▟██▘",
                ],
                "{cols}"
            );
        }
        assert_eq!(with(34), None);
        let p = dark();
        let without =
            |cols| card(&p, false, Surface::Lines, cols, "2026.48.3", false).map(|r| plain(&r));
        for cols in [63, 80, usize::MAX] {
            assert_eq!(
                without(cols).unwrap(),
                [
                    "   ▗███▖     Aspect CLI  v2026.48.3",
                    "  ▖▜█▘▄▄▄",
                    " ▟█▖▘ ▝██▙   Docs    https://aspect.build/go/cli",
                    " ▝███▛▟██▘   GitHub  https://github.com/aspect-build/aspect-cli",
                ],
                "{cols}"
            );
        }
        for cols in [40, 62] {
            assert_eq!(
                without(cols).unwrap(),
                [
                    "   ▗███▖     Aspect CLI  v2026.48.3",
                    "  ▖▜█▘▄▄▄",
                    " ▟█▖▘ ▝██▙   https://aspect.build/go/cli",
                    " ▝███▛▟██▘",
                ],
                "{cols}"
            );
        }
        assert_eq!(without(39), None);
        let long = "2026.48.100-dev+abc1234";
        for surface in [Surface::Lines, Surface::Screen] {
            assert_eq!(
                card(&p, false, surface, 48, long, false),
                None,
                "{surface:?}"
            );
            assert!(
                card(&p, false, surface, 49, long, false).is_some(),
                "{surface:?}"
            );
        }
    }

    /// Without colour a card is plain text, links and all; with it, the
    /// mark is in `accent`, the name `strong`, the version and labels
    /// `muted`, and each URL a `link`, an OSC 8 one only where the terminal
    /// opens them.
    #[test]
    fn a_cards_styles_and_links_follow_the_stream() {
        let p = dark();
        let rows = card(&p, false, Surface::Lines, 80, "1.2.3", false).unwrap();
        assert!(rows.iter().all(|r| !r.contains('\x1b')), "{rows:?}");
        let rows = card(&p, true, Surface::Lines, 80, "1.2.3", false).unwrap();
        let link = p.sgr("link");
        assert!(rows[0].starts_with(&format!(" {}  ▗███▖  {RESET}", p.sgr("accent"))));
        assert!(rows[0].contains(&format!("{}Aspect CLI{RESET}", p.sgr("strong"))));
        assert!(rows[0].contains(&format!("{MUTED}v1.2.3{RESET}")));
        assert!(rows[2].contains(&format!(
            "{MUTED}Docs{RESET}    {link}https://aspect.build/go/cli{RESET}"
        )));
        assert!(rows.iter().all(|r| !r.contains("\x1b]8")), "{rows:?}");
        let osc8 = linking();
        let rows = card(&osc8, true, Surface::Lines, 80, "1.2.3", false).unwrap();
        assert!(
            rows[2].ends_with(&format!(
                "{}\x1b]8;;{DOCS_URL}\x1b\\aspect.build/go/cli\x1b]8;;\x1b\\{RESET}",
                osc8.sgr("link")
            )),
            "{:?}",
            rows[2]
        );
        let rows = card(&osc8, false, Surface::Lines, 80, "1.2.3", false).unwrap();
        assert!(rows.iter().all(|r| !r.contains('\x1b')), "plain: {rows:?}");
        let words = card(&osc8, true, Surface::Lines, 40, "1.2.3", false).unwrap();
        assert!(
            words[2].contains(&format!("\x1b]8;;{GITHUB_URL}\x1b\\GitHub\x1b]8;;\x1b\\")),
            "{:?}",
            words[2]
        );
    }

    /// On a full screen the links are always OSC 8, and where the palette
    /// writes no SGR the name is bold and the links underlined, every
    /// styled run closed by a reset.
    #[test]
    fn a_screens_card_links_and_marks_without_colour() {
        let rows = card(&Palette::plain(), true, Surface::Screen, 80, "1.2.3", false).unwrap();
        assert!(
            rows[0].starts_with(&format!(
                "   ▗███▖  {RESET}   \x1b[1mAspect CLI{RESET}  v1.2.3{RESET}"
            )),
            "{:?}",
            rows[0]
        );
        assert!(
            rows[3].ends_with(&format!(
                "{RESET}{}\x1b[4m\x1b]8;;{GITHUB_URL}\x1b\\github.com/aspect-build/aspect-cli\x1b]8;;\x1b\\{RESET}",
                " ".repeat(2)
            )),
            "{:?}",
            rows[3]
        );
    }

    /// A theme's logo takes the mark's place: its rows drawn in their
    /// paint where the stream takes colour, plain where not, the name
    /// beside its `name_row`, the links beside its `link_rows`, and its
    /// tagline beside the first free row where it fits whole.
    #[test]
    fn a_themes_logo_takes_the_marks_place() {
        let p = peak();
        let rows = card(&p, false, Surface::Screen, 80, "1.2.3", false).unwrap();
        assert_eq!(
            plain(&rows),
            [
                "   .     Aspect CLI  v1.2.3",
                "   *     Hello from the test theme",
                "  ***",
                " *****   Docs    aspect.build/go/cli",
                "   #     GitHub  github.com/aspect-build/aspect-cli",
            ]
        );
        let rows = card(&p, false, Surface::Lines, 80, "1.2.3", false).unwrap();
        assert_eq!(rows[2], "  *** ", "plain without colour");
        let colored = card(&p, true, Surface::Lines, 80, "1.2.3", false).unwrap();
        assert!(colored[2].starts_with(&format!(" {}", p.logo().unwrap()[2])));
        assert_eq!(
            plain(&card(&p, false, Surface::Screen, 33, "1.2.3", false).unwrap())[1],
            "   *",
            "no room for the tagline whole"
        );
    }

    /// The `peak` test theme: a 5-row logo with a tagline.
    fn peak() -> Palette {
        let lib = aspect_theme::Library {
            config: [(
                "peak".to_string(),
                serde_json::json!({"extends": "aspect-dark", "logo": {
                    "rows": ["  .  ", "  *  ", " *** ", "*****", "  #  "],
                    "paint": ["  s  ", "  s  ", " ggg ", "ggggg", "  t  "],
                    "colors": {"s": "#ffd700", "g": "#2e8b57", "t": 130},
                    "name_row": 0, "link_rows": [3, 4], "tagline": "Hello from the test theme",
                }}),
            )]
            .into(),
            ..Default::default()
        };
        let theme = lib.load("peak").unwrap();
        assert!(theme.warnings.is_empty(), "{:?}", theme.warnings);
        Palette::new(theme, Some(aspect_theme::Depth::Ansi256), false)
    }

    /// A debug build says so in `muted` beside the art's free row, after a
    /// tagline where both fit and in its place where they do not; no width
    /// tier changes for it.
    #[test]
    fn a_debug_build_says_so_beside_the_art() {
        let p = dark();
        let rows = card(&p, true, Surface::Lines, 80, "1.2.3", true).unwrap();
        assert!(
            rows[1].ends_with(&format!("   {MUTED}(debug build){RESET}")),
            "{:?}",
            rows[1]
        );
        for cols in [39, 40, 62, 63] {
            assert_eq!(
                card(&p, false, Surface::Lines, cols, "1.2.3", true).map(|r| r.len()),
                card(&p, false, Surface::Lines, cols, "1.2.3", false).map(|r| r.len()),
                "{cols}"
            );
        }
        let peak = peak();
        let at = |cols| {
            plain(&card(&peak, false, Surface::Lines, cols, "1.2.3", true).unwrap())[1].clone()
        };
        assert_eq!(at(80), "   *     Hello from the test theme  (debug build)");
        assert_eq!(at(40), "   *     (debug build)");
    }

    fn gate(preset: &str) -> CardGate<'_> {
        CardGate {
            banner: true,
            coding_agent: false,
            preset,
            machine_output: false,
            in_tui: false,
            show_logo: true,
        }
    }

    /// The card shows where the banner prints, on a terminal and on CI
    /// alike, under `full` or `emoji` with the theme's `show_logo`; any one
    /// of a coding agent, a program reading the output, the TUI, another
    /// preset or `show_logo` off keeps the line.
    #[test]
    fn the_card_shows_only_where_a_person_reads_a_theme_that_asks_for_it() {
        assert!(gate("full").shows());
        assert!(gate("emoji").shows());
        let on_ci = show_runtime_banner_from(false, true, false);
        assert!(
            CardGate {
                banner: on_ci,
                ..gate("full")
            }
            .shows(),
            "on CI"
        );
        for preset in ["agent", "answer", "bare", "compact"] {
            assert!(!gate(preset).shows(), "{preset}");
        }
        let off = [
            CardGate {
                banner: false,
                ..gate("full")
            },
            CardGate {
                coding_agent: true,
                ..gate("full")
            },
            CardGate {
                machine_output: true,
                ..gate("full")
            },
            CardGate {
                in_tui: true,
                ..gate("full")
            },
            CardGate {
                show_logo: false,
                ..gate("full")
            },
        ];
        for g in off {
            assert!(!g.shows(), "{g:?}");
        }
    }

    /// A card prints once a process: the next banner is the line, and the
    /// card is not drawn again. One too narrow to draw leaves the next
    /// banner free to try; a gate that keeps the line never draws.
    #[test]
    fn the_card_prints_once() {
        let shown = AtomicBool::new(false);
        let rows = || Some(vec!["x".to_string()]);
        assert_eq!(gate("full").take(&shown, || None), None, "too narrow");
        assert!(!shown.load(Ordering::SeqCst));
        assert_eq!(gate("bare").take(&shown, || panic!("drawn")), None);
        assert_eq!(gate("full").take(&shown, rows), rows());
        assert_eq!(
            gate("full").take(&shown, || panic!("drawn again")),
            None,
            "once, not drawn again"
        );
    }
}
