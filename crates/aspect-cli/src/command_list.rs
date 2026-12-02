//! The command lists `aspect --help` and `aspect <group> --help` draw.
//!
//! Every row is a command a user can type: a task, a command group, or one of
//! the binary's built-in commands. The root help sorts rows into sections by
//! [`sections`], the one ordering both the AXL rows and the built-ins go
//! through: the [`KNOWN_CATEGORIES`] in their fixed order, then each other
//! category as a section titled with its own string, ordered ignoring case,
//! then the uncategorised rows under [`OTHER_TITLE`]. Custom categories that
//! differ only in case are one, by [`Spellings`]. A group's help lists its
//! own commands flat, in the same row order.
//!
//! [`render_sections`] lays the sections out within a [`Layout`]'s width,
//! drawn with its [`Glyphs`]. Names fill one column, as wide as the widest
//! name in any section, so summaries and group descriptions start in one
//! column across the whole list. A summary too long for the width wraps,
//! continuing at that column. A group then shows ` · ` and its members,
//! muted, right after its description; that tail is what tells it from a
//! command. A group row too wide for its whole member list wraps its
//! description like a summary, with the member list on a line of its own,
//! shortened there (`… (+N more)`) if need be, or, with no room even for
//! that, left out. Nothing is cut mid-word.

pub use axl_runtime::engine::category::{KNOWN_CATEGORIES, OTHER_TITLE};

use crate::cmd::HELP_COMMAND;

/// The title of the one section a group's help lists its commands under.
pub const COMMANDS_TITLE: &str = "Commands";

/// The widest a command list is drawn: the width when output is not a
/// terminal, and the cap on a terminal's.
pub const MAX_HELP_WIDTH: usize = 100;

/// The narrowest a summary is wrapped to, however wide the name column.
const MIN_TEXT_WIDTH: usize = 20;

/// The characters a command list is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    /// Between a group's description and its member list.
    pub separator: &'static str,
    /// Where a member list is shortened.
    pub ellipsis: &'static str,
}

impl Glyphs {
    pub const UNICODE: Glyphs = Glyphs {
        separator: " · ",
        ellipsis: "…",
    };
    pub const ASCII: Glyphs = Glyphs {
        separator: " - ",
        ellipsis: "...",
    };

    /// `banner`, the identity line atop every help screen, drawn with these
    /// glyphs: in ASCII its one non-ASCII character, a dash, becomes `-`.
    pub fn banner(&self, banner: String) -> String {
        if *self == Glyphs::ASCII {
            banner.replace(|c: char| !c.is_ascii(), "-")
        } else {
            banner
        }
    }

    /// The glyphs for `locale`, the first of `LC_ALL`, `LC_CTYPE` and `LANG`
    /// that is set: ASCII when it names something other than UTF-8. An unset
    /// locale gets Unicode, as the rest of the help prints it unconditionally.
    pub fn for_locale(locale: Option<&str>) -> Glyphs {
        match locale.map(str::to_ascii_lowercase) {
            Some(value) if !value.contains("utf-8") && !value.contains("utf8") => Glyphs::ASCII,
            _ => Glyphs::UNICODE,
        }
    }
}

/// How wide a command list is and what it is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub width: usize,
    pub glyphs: Glyphs,
}

impl Layout {
    /// What tests draw with: piped output in a UTF-8 locale.
    #[cfg(test)]
    pub const PIPED: Layout = Layout {
        width: MAX_HELP_WIDTH,
        glyphs: Glyphs::UNICODE,
    };

    /// The layout for a terminal `columns` wide (`None` when output is not a
    /// terminal, which gets [`MAX_HELP_WIDTH`] so it is the same everywhere)
    /// and `locale` (see [`Glyphs::for_locale`]).
    pub fn new(columns: Option<usize>, locale: Option<&str>) -> Layout {
        Layout {
            width: columns.map_or(MAX_HELP_WIDTH, |c| c.min(MAX_HELP_WIDTH)),
            glyphs: Glyphs::for_locale(locale),
        }
    }

    /// The layout of this process: stdout's terminal width and the locale
    /// from the environment.
    pub fn of_process() -> Layout {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .filter_map(|var| std::env::var(var).ok())
            .find(|value| !value.is_empty());
        Layout::new(stdout_columns(), locale.as_deref())
    }
}

/// Stdout's terminal width, `None` when it is not a terminal. Help is
/// written to stdout, a bare `aspect` or `aspect <group>` included (`main`
/// sends it there), so this is the stream its width is measured on.
#[cfg(unix)]
fn stdout_columns() -> Option<usize> {
    columns_of(libc::STDOUT_FILENO)
}

#[cfg(not(unix))]
fn stdout_columns() -> Option<usize> {
    None
}

/// The width of the terminal `fd` is, by `TIOCGWINSZ`; `None` when it is
/// not a terminal or reports no width.
#[cfg(unix)]
fn columns_of(fd: std::os::fd::RawFd) -> Option<usize> {
    // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, which
    // points at a valid zeroed slot; the return code is checked.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0;
    (ok && ws.ws_col > 0).then_some(usize::from(ws.ws_col))
}

/// One command in a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    /// A command's summary, or a group's description (empty when it has none).
    pub about: String,
    /// A group's members, `None` for a command that is not a group.
    pub members: Option<Vec<String>>,
    /// The category id or custom title; empty when uncategorised.
    pub category: String,
}

/// Where `category` sorts among sections: known ids in their fixed order,
/// then custom titles ignoring case, then uncategorised.
fn rank(category: &str) -> (usize, String, &str) {
    if category.is_empty() {
        return (KNOWN_CATEGORIES.len() + 1, String::new(), "");
    }
    match KNOWN_CATEGORIES.iter().position(|(id, _)| *id == category) {
        Some(i) => (i, String::new(), ""),
        None => (KNOWN_CATEGORIES.len(), category.to_lowercase(), category),
    }
}

/// The section title for `category`, without the trailing `:` the renderer
/// adds.
pub fn title(category: &str) -> &str {
    if category.is_empty() {
        return OTHER_TITLE;
    }
    KNOWN_CATEGORIES
        .iter()
        .find(|(id, _)| *id == category)
        .map_or(category, |(_, title)| title)
}

/// The category most of `categories` name, ignoring empty ones; a tie goes to
/// the category whose section comes first. `None` when none is named.
pub fn majority<'a>(categories: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut counts: Vec<(&str, usize)> = vec![];
    for category in categories.into_iter().filter(|c| !c.is_empty()) {
        match counts.iter_mut().find(|(c, _)| *c == category) {
            Some((_, n)) => *n += 1,
            None => counts.push((category, 1)),
        }
    }
    counts
        .into_iter()
        .max_by(|(a, an), (b, bn)| an.cmp(bn).then_with(|| rank(b).cmp(&rank(a))))
        .map(|(c, _)| c.to_owned())
}

/// Sort `rows` alphabetically by name, except that `help` goes last.
pub fn sort_rows(rows: &mut [Row]) {
    rows.sort_by(|a, b| (a.name == HELP_COMMAND, &a.name).cmp(&(b.name == HELP_COMMAND, &b.name)));
}

/// How custom categories are spelled: those that differ only in case (by
/// Unicode lowercase) are one category, spelled as it is first seen. Applied
/// once, to every category, before anything compares, counts or shows them.
#[derive(Debug, Default)]
pub struct Spellings(Vec<(String, String)>);

impl Spellings {
    /// The spellings of `named`, `(command, category)` pairs, the first by
    /// command winning, and one warning for each other spelling.
    pub fn new<'a>(named: impl IntoIterator<Item = (&'a str, &'a str)>) -> (Self, Vec<String>) {
        let mut named: Vec<(&str, &str)> = named.into_iter().collect();
        named.sort();
        let mut spellings = Spellings::default();
        let mut warned: Vec<&str> = vec![];
        let mut warnings = vec![];
        for (command, category) in named {
            if category.is_empty() || rank(category).0 != KNOWN_CATEGORIES.len() {
                continue;
            }
            let folded = category.to_lowercase();
            match spellings.0.iter().find(|(key, _)| *key == folded) {
                None => spellings.0.push((folded, category.to_owned())),
                Some((_, first)) if first != category && !warned.contains(&category) => {
                    warnings.push(format!(
                        "category {category:?} of {command:?} is listed under {first:?}: \
                         categories that differ only in case are one section, spelled as \
                         its first command by name spells it",
                    ));
                    warned.push(category);
                }
                Some(_) => {}
            }
        }
        (spellings, warnings)
    }

    /// `category` as it is spelled: its first spelling when it is a custom
    /// category seen before, else as it is.
    pub fn fold(&self, category: &str) -> String {
        if rank(category).0 != KNOWN_CATEGORIES.len() {
            return category.to_owned();
        }
        let folded = category.to_lowercase();
        self.0
            .iter()
            .find(|(key, _)| *key == folded)
            .map_or(category, |(_, first)| first.as_str())
            .to_owned()
    }
}

/// Group `rows` into titled sections, in section order, each sorted by
/// [`sort_rows`]. Their categories are already spelled ([`Spellings`]).
pub fn sections(rows: Vec<Row>) -> Vec<(String, Vec<Row>)> {
    let mut rows = rows;
    rows.sort_by(|a, b| rank(&a.category).cmp(&rank(&b.category)));
    let mut out: Vec<(String, Vec<Row>)> = vec![];
    for row in rows {
        let section = title(&row.category).to_owned();
        match out.last_mut() {
            Some((last, members)) if *last == section => members.push(row),
            _ => out.push((section, vec![row])),
        }
    }
    for (_, members) in &mut out {
        sort_rows(members);
    }
    out
}

/// The columns `s` takes on a terminal: its characters, less any SGR escape
/// sequences (a fallback summary is styled).
fn width(s: &str) -> usize {
    let mut n = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            n += 1;
        }
    }
    n
}

/// `items` joined with `, `, or as many as fit in `budget` columns followed by
/// `, <ellipsis> (+N more)`. At least the first item is kept, so the result
/// can exceed `budget`.
pub fn elide(items: &[String], budget: usize, ellipsis: &str) -> String {
    let full = items.join(", ");
    if width(&full) <= budget || items.len() <= 1 {
        return full;
    }
    let more = |n: usize| format!(", {ellipsis} (+{n} more)");
    let mut kept = items[0].clone();
    for (i, item) in items.iter().enumerate().skip(1) {
        let next = format!("{kept}, {item}");
        let rest = items.len() - i - 1;
        let fits = if rest == 0 {
            width(&next) <= budget
        } else {
            width(&next) + width(&more(rest)) <= budget
        };
        if !fits {
            return format!("{kept}{}", more(items.len() - i));
        }
        kept = next;
    }
    kept
}

/// `text` wrapped at spaces into lines of at most `budget` columns; a word
/// longer than that gets a line of its own. Line breaks in `text` are kept.
fn wrap(text: &str, budget: usize) -> Vec<String> {
    let mut lines = vec![];
    for paragraph in text.split('\n') {
        let mut line = String::new();
        for word in paragraph.split(' ').filter(|w| !w.is_empty()) {
            if !line.is_empty() && width(&line) + 1 + width(word) > budget {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(line);
    }
    lines
}

/// The narrowest form of a member list: the shortest [`elide`] keeps, or
/// the whole list when that is narrower.
fn shortest_list(members: &[String], ellipsis: &str) -> String {
    let whole = members.join(", ");
    let elided = elide(members, 0, ellipsis);
    if width(&whole) <= width(&elided) {
        whole
    } else {
        elided
    }
}

/// A described group's lines after its name column, each as its plain text
/// and its muted member list, fitted into `budget` columns as the module docs
/// describe. When the whole member list fits on the description's line it
/// goes there, right after it. Otherwise the description wraps at spaces,
/// never mid-word, and the member list follows on a line of its own,
/// shortened if need be, or is left out when even its shortest form does
/// not fit.
fn group_lines(
    about: &str,
    members: &[String],
    budget: usize,
    glyphs: &Glyphs,
) -> Vec<(String, String)> {
    let whole = members.join(", ");
    if width(about) + width(glyphs.separator) + width(&whole) <= budget {
        return vec![(format!("{about}{}", glyphs.separator), whole)];
    }
    let mut lines: Vec<(String, String)> = wrap(about, budget.max(MIN_TEXT_WIDTH))
        .into_iter()
        .map(|line| (line, String::new()))
        .collect();
    let lead = glyphs.separator.trim_start();
    if width(lead) + width(&shortest_list(members, glyphs.ellipsis)) <= budget {
        let list = elide(members, budget - width(lead), glyphs.ellipsis);
        lines.push((lead.to_owned(), list));
    }
    lines
}

/// Render `sections`, each its title with a trailing `:` then a line per
/// row, a blank line between them, fitted into `layout` as the module docs
/// describe, with one name column for them all. `paint` styles text by
/// palette role.
pub fn render_sections(
    sections: &[(String, Vec<Row>)],
    layout: &Layout,
    paint: &dyn Fn(&str, &str) -> String,
) -> String {
    let glyphs = &layout.glyphs;
    let all = || sections.iter().flat_map(|(_, rows)| rows);
    let name_width = all().map(|r| width(&r.name)).max().unwrap_or(0);
    let column = 2 + name_width + 2;
    let avail = layout.width.saturating_sub(column);
    let indent = format!("\n{}", " ".repeat(column));

    let mut sections_out = vec![];
    for (title, rows) in sections {
        let mut out = paint("title", &format!("{title}:"));
        for row in rows {
            out.push_str(&format!(
                "\n  {}{}",
                paint("strong", &row.name),
                " ".repeat(column - 2 - width(&row.name)),
            ));
            match &row.members {
                None => out.push_str(&wrap(&row.about, avail.max(MIN_TEXT_WIDTH)).join(&indent)),
                Some(members) if row.about.is_empty() => {
                    out.push_str(&paint("muted", &elide(members, avail, glyphs.ellipsis)));
                }
                Some(members) => {
                    let lines = group_lines(&row.about, members, avail, glyphs);
                    for (i, (text, list)) in lines.iter().enumerate() {
                        if i > 0 {
                            out.push_str(&indent);
                        }
                        out.push_str(text);
                        if !list.is_empty() {
                            out.push_str(&paint("muted", list));
                        }
                    }
                }
            }
            let trimmed = out.trim_end_matches(' ').len();
            out.truncate(trimmed);
        }
        sections_out.push(out);
    }
    sections_out.join("\n\n")
}

/// [`render_sections`] for a single section.
pub fn render_section(
    title: &str,
    rows: &[Row],
    layout: &Layout,
    paint: &dyn Fn(&str, &str) -> String,
) -> String {
    render_sections(&[(title.to_owned(), rows.to_vec())], layout, paint)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(_role: &str, text: &str) -> String {
        text.to_owned()
    }

    fn at(width: usize) -> Layout {
        Layout {
            width,
            ..Layout::PIPED
        }
    }

    fn command(name: &str, category: &str) -> Row {
        Row {
            name: name.to_owned(),
            about: format!("{name} summary"),
            members: None,
            category: category.to_owned(),
        }
    }

    fn group(name: &str, about: &str, members: &[&str], category: &str) -> Row {
        Row {
            name: name.to_owned(),
            about: about.to_owned(),
            members: Some(members.iter().map(|m| m.to_string()).collect()),
            category: category.to_owned(),
        }
    }

    fn titles(sections: &[(String, Vec<Row>)]) -> Vec<&str> {
        sections.iter().map(|(t, _)| t.as_str()).collect()
    }

    fn names(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.name.as_str()).collect()
    }

    #[test]
    fn known_ids_come_first_in_their_fixed_order() {
        let s = sections(vec![
            command("mcp", "cli"),
            command("lint", "code"),
            command("build", "build"),
        ]);
        assert_eq!(titles(&s), ["Build & test", "Code", "CLI"]);
    }

    #[test]
    fn a_custom_category_is_its_own_section_after_the_known_ones() {
        let s = sections(vec![
            command("ship", "Release"),
            command("audit", "Compliance"),
            command("build", "build"),
            command("misc", ""),
        ]);
        assert_eq!(
            titles(&s),
            ["Build & test", "Compliance", "Release", OTHER_TITLE]
        );
    }

    #[test]
    fn an_uncategorised_command_goes_last_under_other_commands() {
        let s = sections(vec![command("misc", ""), command("cli", "cli")]);
        assert_eq!(titles(&s), ["CLI", "Other commands"]);
        assert_eq!(names(&s[1].1), ["misc"]);
    }

    #[test]
    fn rows_sort_alphabetically_with_help_last() {
        let s = sections(vec![
            command("help", "cli"),
            command("version", "cli"),
            group("axl", "", &["add"], "cli"),
            command("describe", "cli"),
        ]);
        assert_eq!(names(&s[0].1), ["axl", "describe", "version", "help"]);
    }

    #[test]
    fn the_majority_category_wins() {
        assert_eq!(majority(["ci", "build", "ci", ""]).as_deref(), Some("ci"));
        assert_eq!(majority(["", ""]), None);
    }

    #[test]
    fn a_majority_tie_goes_to_the_section_listed_first() {
        assert_eq!(majority(["cli", "build"]).as_deref(), Some("build"));
        assert_eq!(majority(["Zeta", "cli"]).as_deref(), Some("cli"));
        assert_eq!(majority(["Zeta", "Alpha"]).as_deref(), Some("Alpha"));
    }

    #[test]
    fn a_group_lists_its_members_right_after_its_description() {
        let rows = vec![
            command("gc", "workspace"),
            group(
                "worktree",
                "Isolated checkouts for parallel work",
                &["add", "inspect", "list"],
                "workspace",
            ),
            group("setup", "Set up a workspace", &["bazelrc"], "workspace"),
            group("bare", "", &["one", "two"], "workspace"),
        ];
        let out = render_section("Workspace", &rows, &at(200), &plain);
        assert_eq!(
            out,
            "Workspace:\n\
             \x20 gc        gc summary\n\
             \x20 worktree  Isolated checkouts for parallel work · add, inspect, list\n\
             \x20 setup     Set up a workspace · bazelrc\n\
             \x20 bare      one, two"
        );
    }

    #[test]
    fn a_member_list_too_long_for_the_line_moves_to_its_own() {
        let rows = vec![group(
            "auth",
            "Sign in",
            &["configure", "login", "logout", "remove"],
            "",
        )];
        // 2 + "auth" + 2 = 8 columns of name; the whole list does not fit
        // after "Sign in · ", so it moves to a line of its own, shortened.
        let out = render_section("T", &rows, &at(8 + 10 + 22), &plain);
        assert_eq!(
            out,
            "T:\n  auth  Sign in\n        · configure, login, … (+2 more)"
        );
    }

    /// Too narrow for one line, a group's description wraps at spaces and
    /// its member list follows on a line of its own; with no room even for
    /// that, the list is left out. A description is never cut mid-word.
    #[test]
    fn a_narrow_group_row_wraps_instead_of_cutting() {
        let rows = vec![
            group("a", "Short", &["x"], ""),
            group(
                "auth",
                "Sign in and manage credentials",
                &["configure", "login"],
                "",
            ),
        ];
        // Name column 8: `a` fits on one line, `auth`'s whole list does not.
        assert_eq!(
            render_section("T", &rows, &at(8 + 30), &plain),
            "T:\n  a     Short · x\n  auth  Sign in and manage credentials\n        · configure, login"
        );
        assert_eq!(
            render_section("T", &rows[1..], &at(8 + 20), &plain),
            "T:\n  auth  Sign in and manage\n        credentials\n        · configure, login"
        );
        let tight = render_section("T", &rows[1..], &at(8 + 12), &plain);
        assert!(!tight.contains("configure"), "{tight}");
        assert!(
            tight.contains("Sign in and manage") && tight.contains("credentials"),
            "{tight}"
        );
    }

    #[test]
    fn a_member_list_keeps_the_members_that_fit() {
        let members: Vec<String> = (0..5).map(|i| format!("mem{i}")).collect();
        assert_eq!(elide(&members, 28, "…"), "mem0, mem1, mem2, mem3, mem4");
        assert_eq!(elide(&members, 23, "…"), "mem0, mem1, … (+3 more)");
        assert_eq!(elide(&members, 22, "…"), "mem0, … (+4 more)");
        assert_eq!(elide(&members, 0, "…"), "mem0, … (+4 more)");
    }

    /// One name column serves every section, set by the widest name in any
    /// of them; each group's members follow its own description.
    #[test]
    fn every_section_shares_one_column() {
        let sections = vec![
            (
                "A".to_owned(),
                vec![command("gc", ""), group("cache", "Caches", &["diff"], "")],
            ),
            (
                "B".to_owned(),
                vec![
                    command("output-bases", ""),
                    group("auth", "Sign in and out", &["login"], ""),
                ],
            ),
        ];
        assert_eq!(
            render_sections(&sections, &Layout::PIPED, &plain),
            "A:\n\
             \x20 gc            gc summary\n\
             \x20 cache         Caches · diff\n\
             \n\
             B:\n\
             \x20 output-bases  output-bases summary\n\
             \x20 auth          Sign in and out · login"
        );
    }

    #[test]
    fn the_member_list_is_muted() {
        let paint = |role: &str, text: &str| format!("<{role}>{text}</{role}>");
        let rows = vec![group("cache", "Caches", &["diff"], "")];
        let out = render_section("T", &rows, &Layout::PIPED, &paint);
        assert!(out.ends_with("Caches · <muted>diff</muted>"), "{out}");
    }

    #[test]
    fn custom_sections_sort_ignoring_case() {
        let s = sections(vec![
            command("b", "beta"),
            command("a", "Alpha"),
            command("c", "Gamma"),
        ]);
        assert_eq!(titles(&s), ["Alpha", "beta", "Gamma"]);
    }

    #[test]
    fn piped_output_is_100_columns_and_a_terminal_caps_it() {
        assert_eq!(Layout::new(None, None).width, MAX_HELP_WIDTH);
        assert_eq!(Layout::new(Some(80), None).width, 80);
        assert_eq!(Layout::new(Some(60), None).width, 60);
        assert_eq!(Layout::new(Some(200), None).width, MAX_HELP_WIDTH);
    }

    #[test]
    fn a_non_utf8_locale_draws_in_ascii() {
        assert_eq!(Glyphs::for_locale(None), Glyphs::UNICODE);
        assert_eq!(Glyphs::for_locale(Some("en_US.UTF-8")), Glyphs::UNICODE);
        assert_eq!(Glyphs::for_locale(Some("C.utf8")), Glyphs::UNICODE);
        assert_eq!(Glyphs::for_locale(Some("C")), Glyphs::ASCII);
        assert_eq!(Glyphs::for_locale(Some("en_US.ISO8859-1")), Glyphs::ASCII);

        let rows = vec![group(
            "auth",
            "Sign in",
            &["configure", "login", "logout", "status"],
            "",
        )];
        let ascii = Layout {
            width: 8 + 7 + 3 + 24,
            glyphs: Glyphs::ASCII,
        };
        assert_eq!(
            render_section("T", &rows, &ascii, &plain),
            "T:\n  auth  Sign in\n        - configure, login, logout, status"
        );
    }

    /// A long summary wraps at spaces and continues under the summary
    /// column, within 60, 80 and 100 columns; piped output is 100.
    #[test]
    fn a_long_summary_wraps_with_a_hanging_indent() {
        let summary = "Build Bazel targets. Wraps `bazel build` with retries, remote cache/BES \
                       wiring, and CI status reporting.";
        let rows = vec![
            Row {
                name: "build".to_owned(),
                about: summary.to_owned(),
                members: None,
                category: String::new(),
            },
            command("gc", ""),
        ];
        for budget in [60, 80, 100] {
            let out = render_section("T", &rows, &at(budget), &plain);
            let lines: Vec<&str> = out.lines().collect();
            assert!(lines.iter().all(|l| width(l) <= budget), "{budget}:\n{out}");
            assert!(
                lines[2].starts_with("         ") && !lines[2].starts_with("          "),
                "{out}"
            );
            assert_eq!(
                lines[1..lines.len() - 1]
                    .iter()
                    .map(|l| l.trim_start().trim_start_matches("build").trim())
                    .collect::<Vec<_>>()
                    .join(" "),
                summary,
            );
        }
        assert_eq!(
            render_section("T", &rows, &Layout::PIPED, &plain),
            "T:\n  build  Build Bazel targets. Wraps `bazel build` with retries, remote cache/BES wiring, and CI\n         status reporting.\n  gc     gc summary"
        );
    }

    #[test]
    fn a_styled_summary_wraps_by_its_visible_width() {
        let about = "\x1b[3mgreet\x1b[0m task defined in \x1b[3mtasks/greet.axl\x1b[0m";
        assert_eq!(width(about), "greet task defined in tasks/greet.axl".len());
        assert_eq!(wrap(about, 40), [about]);
    }

    #[test]
    fn custom_categories_differing_only_in_case_are_spelled_as_first_seen() {
        let (spellings, warnings) = Spellings::new([
            ("ship", "release"),
            ("deploy", "Release"),
            ("audit", "RELEASE"),
            ("tag", "release"),
            ("lint", "code"),
        ]);
        for category in ["release", "Release", "RELEASE"] {
            assert_eq!(spellings.fold(category), "RELEASE");
        }
        assert_eq!(spellings.fold("code"), "code", "known ids are left alone");
        assert_eq!(spellings.fold("Other"), "Other");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].starts_with(r#"category "Release" of "deploy" is listed under "RELEASE""#)
        );
        assert!(
            warnings[1].starts_with(r#"category "release" of "ship" is listed under "RELEASE""#)
        );
    }

    #[test]
    fn the_ascii_glyphs_replace_the_banner_dash() {
        let banner = axl_runtime::banner::line_colored("1.2.3", None);
        assert!(!banner.is_ascii(), "{banner}");
        let ascii = Glyphs::ASCII.banner(banner.clone());
        assert!(ascii.is_ascii() && ascii.contains(" - https://"), "{ascii}");
        assert_eq!(Glyphs::UNICODE.banner(banner.clone()), banner);
    }

    #[test]
    fn the_width_is_the_terminals() {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        ws.ws_col = 77;
        ws.ws_row = 24;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty writes the two fds and reads the winsize, all valid.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        assert_eq!(columns_of(slave), Some(77));
        unsafe {
            libc::close(master);
            libc::close(slave);
        }

        let (reader, writer) = std::io::pipe().expect("pipe");
        use std::os::fd::AsRawFd;
        assert_eq!(columns_of(writer.as_raw_fd()), None);
        drop(reader);
    }
}
