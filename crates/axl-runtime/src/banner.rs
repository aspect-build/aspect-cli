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
//! with `show_logo` prints it as the first runtime banner of the process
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

/// Set once this process has printed the card as a banner ([`runtime_card`]).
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

/// How a card is drawn ([`card`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// Lines in a log or on a terminal: plain where there is no colour, and
    /// a link an OSC 8 one only where the terminal opens them
    /// ([`Palette::hyperlinks`]); the full card writes each URL as its
    /// link's text, so it reads either way.
    Lines,
    /// A full-screen console, which draws regardless: links always OSC 8,
    /// the name bold and the links underlined where the palette writes no
    /// SGR, and every styled run closed by a reset, as its rows are fitted
    /// to the screen.
    Screen,
}

/// The logo card `cols` wide, a row for each of the art's rows, or None
/// where it is too narrow for the art with the name and version beside it:
/// the theme's logo (else the Aspect mark in `accent`) with `Aspect CLI`
/// (`strong`) and `v<version>` (`muted`) beside its `name_row`; the docs and
/// the source beside its `link_rows`, each label (`muted`) then its URL as a
/// link (`link`), where the full card fits, else `Docs · GitHub` as links
/// beside the first link row; and a logo's tagline (`muted`) beside its
/// first row taking neither, where it fits whole. Each row is a space, the
/// art's row, then what sits beside it [`CARD_GAP`] cells on; nothing pads a
/// row out to `cols`. `colored` is whether the stream takes colour: without
/// it, no role is styled and a logo's rows are plain.
pub fn card(
    palette: &Palette,
    colored: bool,
    surface: Surface,
    cols: usize,
    version: &str,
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
    let shown = |url: &str| url.trim_start_matches("https://").to_string();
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
    let words_cells = width(&labels.join(" · "));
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
    } else {
        let words: Vec<String> = CARD_LINKS.iter().map(|(l, u)| linked(u, l)).collect();
        beside.insert(link_rows[0], words.join(&styled(sgr("muted"), " · ")));
    }
    let free = (0..rows.len()).find(|at| *at != name_row && !link_rows.contains(at));
    if let Some(at) = free.filter(|_| !tagline.is_empty() && lead + width(tagline) <= cols) {
        beside.insert(at, styled(sgr("muted"), tagline));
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
/// a card has printed, every later banner of the process is the line. The
/// card fits the terminal's width, the line where it is narrower than the
/// card's narrowest form; on CI, which has no width to read, it is the full
/// card.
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

    const FULL_CARD: [&str; 4] = [
        "   ▗███▖     Aspect CLI  v2026.48.3",
        "  ▖▜█▘▄▄▄",
        " ▟█▖▘ ▝██▙   Docs    aspect.build/go/cli",
        " ▝███▛▟██▘   GitHub  github.com/aspect-build/aspect-cli",
    ];

    /// The full card from 55 columns (the mark, a gap, the longest link
    /// with its label), the links as words beside the mark down to 35 (the
    /// name and version beside it), none below; no width at all is the
    /// full card. A longer version needs more.
    #[test]
    fn the_card_has_three_widths() {
        let p = dark();
        let at = |cols| card(&p, false, Surface::Lines, cols, "2026.48.3");
        for cols in [55, 80, usize::MAX] {
            assert_eq!(plain(&at(cols).unwrap()), FULL_CARD, "{cols}");
        }
        for cols in [35, 54] {
            assert_eq!(
                plain(&at(cols).unwrap()),
                [
                    "   ▗███▖     Aspect CLI  v2026.48.3",
                    "  ▖▜█▘▄▄▄",
                    " ▟█▖▘ ▝██▙   Docs · GitHub",
                    " ▝███▛▟██▘",
                ],
                "{cols}"
            );
        }
        assert_eq!(at(34), None);
        let long = "2026.48.100-dev+abc1234";
        assert_eq!(card(&p, false, Surface::Lines, 48, long), None);
        assert!(card(&p, false, Surface::Lines, 49, long).is_some());
    }

    /// Without colour a card is plain text, links and all; with it, the
    /// mark is in `accent`, the name `strong`, the version and labels
    /// `muted`, and each URL a `link`, an OSC 8 one only where the terminal
    /// opens them.
    #[test]
    fn a_cards_styles_and_links_follow_the_stream() {
        let p = dark();
        let rows = card(&p, false, Surface::Lines, 80, "1.2.3").unwrap();
        assert!(rows.iter().all(|r| !r.contains('\x1b')), "{rows:?}");
        let rows = card(&p, true, Surface::Lines, 80, "1.2.3").unwrap();
        let link = p.sgr("link");
        assert!(rows[0].starts_with(&format!(" {}  ▗███▖  {RESET}", p.sgr("accent"))));
        assert!(rows[0].contains(&format!("{}Aspect CLI{RESET}", p.sgr("strong"))));
        assert!(rows[0].contains(&format!("{MUTED}v1.2.3{RESET}")));
        assert!(rows[2].contains(&format!(
            "{MUTED}Docs{RESET}    {link}aspect.build/go/cli{RESET}"
        )));
        assert!(rows.iter().all(|r| !r.contains("\x1b]8")), "{rows:?}");
        let linking = Palette::new(
            aspect_theme::Theme::aspect_dark(),
            Some(aspect_theme::Depth::Ansi256),
            true,
        );
        let rows = card(&linking, true, Surface::Lines, 80, "1.2.3").unwrap();
        assert!(
            rows[2].ends_with(&format!(
                "{}\x1b]8;;{DOCS_URL}\x1b\\aspect.build/go/cli\x1b]8;;\x1b\\{RESET}",
                linking.sgr("link")
            )),
            "{:?}",
            rows[2]
        );
        let rows = card(&linking, false, Surface::Lines, 80, "1.2.3").unwrap();
        assert!(rows.iter().all(|r| !r.contains('\x1b')), "plain: {rows:?}");
        let words = card(&linking, true, Surface::Lines, 40, "1.2.3").unwrap();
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
        let rows = card(&Palette::plain(), true, Surface::Screen, 80, "1.2.3").unwrap();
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
        let p = Palette::new(theme, Some(aspect_theme::Depth::Ansi256), false);
        let rows = card(&p, false, Surface::Lines, 80, "1.2.3").unwrap();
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
        assert_eq!(rows[2], "  *** ", "plain without colour");
        let colored = card(&p, true, Surface::Lines, 80, "1.2.3").unwrap();
        assert!(colored[2].starts_with(&format!(" {}", p.logo().unwrap()[2])));
        assert_eq!(
            plain(&card(&p, false, Surface::Lines, 33, "1.2.3").unwrap())[1],
            "   *",
            "no room for the tagline whole"
        );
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
