//! A frame drawn as rows (`Screen.draw()`): the bytes that make the
//! terminal show them, every row or only those that changed.
//!
//! Each row written is placed on its line (`CSI <r>;1H`), its colours
//! reset (`CSI 0m`) and its line cleared (`CSI K`) before its text. The
//! reset makes each row show the same whichever rows were written before
//! it, so writing only some of them shows what writing them all would:
//! neither the row's text nor its line's clear takes a colour another row
//! left set. Cleared after its text instead, a row as wide as the screen
//! would lose its last column, where the cursor waits. A row is one line
//! of the screen: the screen does not wrap (`?7l`), so a row wider than
//! the screen is cut at its edge, never carried onto the next line. Once
//! anything is written the cursor goes to the bottom left, so it rests in
//! one place (where an input method's window opens) whichever rows were
//! written last.

use std::io::Write;

/// The bytes that make a terminal `height` lines tall show `rows` from its
/// top line, with the lines below them blank, the cursor left at the
/// bottom left. With `shown`, the rows the terminal shows now (what the
/// last of these bytes drew), only the rows that differ from them are
/// written, and the lines below `rows` are cleared only when `shown` had
/// more: nothing at all when nothing differs. With None, when what the
/// terminal shows is not known, every row is written and every line below
/// is cleared. Rows past `height` are left out.
pub(super) fn rows_bytes(shown: Option<&[String]>, rows: &[String], height: usize) -> Vec<u8> {
    let rows = &rows[..rows.len().min(height)];
    let mut out = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if shown.is_some_and(|s| s.get(i) == Some(row)) {
            continue;
        }
        let _ = write!(out, "\x1b[{};1H\x1b[0m\x1b[K", i + 1);
        out.extend_from_slice(row.as_bytes());
    }
    let below = match shown {
        Some(s) => s.len() > rows.len(),
        None => rows.len() < height,
    };
    if below {
        let _ = write!(out, "\x1b[{};1H\x1b[0m\x1b[J", rows.len() + 1);
    }
    if !out.is_empty() {
        let _ = write!(out, "\x1b[{height};1H");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `rows` as one frame written whole, the way a frame is written with
    /// `write()`: home, each row cleared before it is written, a newline
    /// between rows, and the lines below cleared when there are fewer rows
    /// than the screen has.
    fn whole(rows: &[String], height: usize) -> Vec<u8> {
        let rows = &rows[..rows.len().min(height)];
        let mut out = b"\x1b[H".to_vec();
        let joined: Vec<String> = rows.iter().map(|r| format!("\x1b[K{r}")).collect();
        out.extend_from_slice(joined.join("\r\n").as_bytes());
        if rows.len() < height {
            out.extend_from_slice(b"\r\n\x1b[J");
        }
        out
    }

    /// Each line of what `parser` shows, its text and every cell's colours
    /// and attributes.
    fn screen(parser: &vt100::Parser) -> Vec<Vec<u8>> {
        let (_, cols) = parser.screen().size();
        parser.screen().rows_formatted(0, cols).collect()
    }

    /// What a terminal `height` lines tall shows after `bytes`.
    fn shown_after(bytes: &[u8], height: usize, cols: u16) -> Vec<Vec<u8>> {
        let mut parser = vt100::Parser::new(height as u16, cols, 0);
        parser.process(bytes);
        screen(&parser)
    }

    fn rows(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|t| t.to_string()).collect()
    }

    /// The first frame, nothing known of the screen, writes every row and
    /// clears the lines below them; the cursor ends at the bottom left.
    #[test]
    fn a_first_frame_writes_every_row() {
        assert_eq!(
            rows_bytes(None, &rows(&["a", "b"]), 4),
            b"\x1b[1;1H\x1b[0m\x1b[Ka\x1b[2;1H\x1b[0m\x1b[Kb\x1b[3;1H\x1b[0m\x1b[J\x1b[4;1H"
        );
        // As tall as the screen: nothing below to clear.
        assert_eq!(
            rows_bytes(None, &rows(&["a", "b"]), 2),
            b"\x1b[1;1H\x1b[0m\x1b[Ka\x1b[2;1H\x1b[0m\x1b[Kb\x1b[2;1H"
        );
    }

    /// With the rows shown known, only those that changed are written; the
    /// lines below are cleared only when the screen showed more rows;
    /// nothing at all is written when nothing changed.
    #[test]
    fn only_the_rows_that_changed_are_written() {
        let before = rows(&["head", "one", "two", "foot"]);
        assert_eq!(rows_bytes(Some(&before), &before, 10), b"");
        assert_eq!(
            rows_bytes(Some(&before), &rows(&["head", "ONE", "two", "foot"]), 10),
            b"\x1b[2;1H\x1b[0m\x1b[KONE\x1b[10;1H"
        );
        assert_eq!(
            rows_bytes(Some(&before), &rows(&["head", "one"]), 10),
            b"\x1b[3;1H\x1b[0m\x1b[J\x1b[10;1H"
        );
        assert_eq!(
            rows_bytes(
                Some(&before),
                &rows(&["head", "one", "two", "foot", "more"]),
                10
            ),
            b"\x1b[5;1H\x1b[0m\x1b[Kmore\x1b[10;1H"
        );
        assert_eq!(
            rows_bytes(Some(&before), &[], 10),
            b"\x1b[1;1H\x1b[0m\x1b[J\x1b[10;1H"
        );
    }

    /// Rows past the screen's last line are left out, never written onto it.
    #[test]
    fn rows_past_the_last_line_are_left_out() {
        assert_eq!(
            rows_bytes(None, &rows(&["a", "b", "c"]), 2),
            b"\x1b[1;1H\x1b[0m\x1b[Ka\x1b[2;1H\x1b[0m\x1b[Kb\x1b[2;1H"
        );
        assert_eq!(
            rows_bytes(Some(&rows(&["a", "b"])), &rows(&["a", "b", "c"]), 2),
            b""
        );
    }

    /// A terminal (`vt100`) shown a run of frames, each as its changed rows
    /// alone, shows after each exactly what it shows when that frame is
    /// drawn with every row written, and, where every row ends with its
    /// colours closed, what it shows when the frame is written whole as
    /// `write()` sends it: rows scrolled, added and dropped, coloured rows
    /// (a background colour, which a line's clear takes), wide characters,
    /// links (OSC 8, which the terminal draws as text) and a frame as tall
    /// as the screen. The last frames leave a colour open on a row and
    /// change only the row below it: the reset before each row is what
    /// keeps that row from taking the colour when every row is written,
    /// and not when only it is.
    #[test]
    fn changed_rows_show_what_the_whole_frame_shows() {
        let (height, cols) = (8usize, 30u16);
        let link = |url: &str, text: &str| format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\");
        let mut frames: Vec<(Vec<String>, bool)> = vec![];
        let mut log: Vec<String> = vec![];
        for i in 0..24 {
            log.push(format!(
                "line {i} {}",
                if i % 3 == 0 { "✅ 漢字" } else { "plain" }
            ));
            let mut rows = vec![format!(
                "\x1b[44m\x1b[97m header {i:>3} \x1b[0m {}",
                ["⠋", "⠙", "⠹"][i % 3]
            )];
            let tail = &log[log.len().saturating_sub(4)..];
            rows.extend(tail.iter().map(|l| format!("\x1b[2m{l}\x1b[0m")));
            if i % 5 != 0 {
                rows.push(format!("see {} here", link("https://x.test/a", "docs")));
            }
            if i % 7 == 3 {
                rows.truncate(2);
            }
            if i % 11 == 10 {
                rows.extend((0..9).map(|r| format!("full {r} {}", "x".repeat(r))));
            }
            frames.push((rows, true));
        }
        for below in ["x", "X", "x again"] {
            let open = rows(&["head", "\x1b[41mleft open", below, "last\x1b[0m"]);
            frames.push((open, false));
        }
        let mut diffed = vt100::Parser::new(height as u16, cols, 0);
        let mut shown: Option<Vec<String>> = None;
        for (i, (rows, closed)) in frames.iter().enumerate() {
            diffed.process(&rows_bytes(shown.as_deref(), rows, height));
            assert_eq!(
                screen(&diffed),
                shown_after(&rows_bytes(None, rows, height), height, cols),
                "frame {i}, every row written: {rows:?}"
            );
            if *closed {
                assert_eq!(
                    screen(&diffed),
                    shown_after(&whole(rows, height), height, cols),
                    "frame {i}, written whole: {rows:?}"
                );
            }
            shown = Some(rows[..rows.len().min(height)].to_vec());
        }
    }
}
