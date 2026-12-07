//! A frame drawn as rows (`Screen.draw()`): the bytes that make the
//! terminal show them, every row or only those that changed.
//!
//! Each row written is placed on its line (`CSI <r>;1H`), its colours
//! reset (`CSI 0m`) and its line cleared (`CSI K`) before its text, so it
//! shows the same whichever rows were written before it, and the line's
//! clear never takes a colour the row above left set. Cleared after its
//! text instead, a row as wide as the screen would lose its last column,
//! where the cursor waits. A row is one line of the screen: the screen
//! does not wrap (`?7l`), so a row wider than the screen is cut at its
//! edge, never carried onto the next line.

use std::io::Write;

/// The bytes that make a terminal `height` lines tall show `rows` from its
/// top line, with the lines below them blank. With `shown`, the rows it
/// shows now (as the last of these bytes left it), only the rows that
/// differ from them are written, and the lines below `rows` are cleared
/// only when `shown` had more. With None, when what the terminal shows is
/// not known, every row is written and every line below is cleared. Rows
/// past `height` are left out.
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

    fn rows(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|t| t.to_string()).collect()
    }

    /// The first frame, nothing known of the screen, writes every row and
    /// clears the lines below them.
    #[test]
    fn a_first_frame_writes_every_row() {
        assert_eq!(
            rows_bytes(None, &rows(&["a", "b"]), 4),
            b"\x1b[1;1H\x1b[0m\x1b[Ka\x1b[2;1H\x1b[0m\x1b[Kb\x1b[3;1H\x1b[0m\x1b[J"
        );
        // As tall as the screen: nothing below to clear.
        assert_eq!(
            rows_bytes(None, &rows(&["a", "b"]), 2),
            b"\x1b[1;1H\x1b[0m\x1b[Ka\x1b[2;1H\x1b[0m\x1b[Kb"
        );
    }

    /// With the rows shown known, only those that changed are written; the
    /// lines below are cleared only when the screen showed more rows.
    #[test]
    fn only_the_rows_that_changed_are_written() {
        let before = rows(&["head", "one", "two", "foot"]);
        assert_eq!(rows_bytes(Some(&before), &before, 10), b"");
        assert_eq!(
            rows_bytes(Some(&before), &rows(&["head", "ONE", "two", "foot"]), 10),
            b"\x1b[2;1H\x1b[0m\x1b[KONE"
        );
        assert_eq!(
            rows_bytes(Some(&before), &rows(&["head", "one"]), 10),
            b"\x1b[3;1H\x1b[0m\x1b[J"
        );
        assert_eq!(
            rows_bytes(
                Some(&before),
                &rows(&["head", "one", "two", "foot", "more"]),
                10
            ),
            b"\x1b[5;1H\x1b[0m\x1b[Kmore"
        );
        assert_eq!(
            rows_bytes(Some(&before), &[], 10),
            b"\x1b[1;1H\x1b[0m\x1b[J"
        );
    }

    /// Rows past the screen's last line are left out, never written onto it.
    #[test]
    fn rows_past_the_last_line_are_left_out() {
        assert_eq!(
            rows_bytes(None, &rows(&["a", "b", "c"]), 2),
            b"\x1b[1;1H\x1b[0m\x1b[Ka\x1b[2;1H\x1b[0m\x1b[Kb"
        );
        assert_eq!(
            rows_bytes(Some(&rows(&["a", "b"])), &rows(&["a", "b", "c"]), 2),
            b""
        );
    }

    /// A terminal (`vt100`) shown a run of frames, each as its changed rows
    /// alone, shows after each exactly what it shows when that frame is
    /// written whole: rows scrolled, added and dropped, coloured rows (a
    /// background colour, which a line's clear takes), wide characters,
    /// links (OSC 8, which the terminal draws as text) and a frame as tall
    /// as the screen. A row that left a colour set for the next would
    /// break it, which is what the reset before each row guards against.
    #[test]
    fn changed_rows_show_what_the_whole_frame_shows() {
        let (height, cols) = (8usize, 30u16);
        let link = |url: &str, text: &str| format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\");
        let mut frames: Vec<Vec<String>> = vec![];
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
            frames.push(rows);
        }
        let mut diffed = vt100::Parser::new(height as u16, cols, 0);
        let mut shown: Option<Vec<String>> = None;
        for (i, rows) in frames.iter().enumerate() {
            diffed.process(&rows_bytes(shown.as_deref(), rows, height));
            let mut whole_parser = vt100::Parser::new(height as u16, cols, 0);
            whole_parser.process(&whole(rows, height));
            assert_eq!(
                screen(&diffed),
                screen(&whole_parser),
                "frame {i}: {rows:?}"
            );
            shown = Some(rows[..rows.len().min(height)].to_vec());
        }
    }
}
