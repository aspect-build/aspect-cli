/// Join line continuations (a backslash before a line end) and strip
/// whitespace: each non-empty logical line with the 1-based number of the
/// physical line it starts on.
pub(crate) fn process(content: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start = 1;
    let pieces: Vec<&str> = content.split('\n').collect();
    let last = pieces.len() - 1;
    for (i, piece) in pieces.into_iter().enumerate() {
        if current.is_empty() {
            start = i + 1;
        }

        // Only a backslash a line end follows joins the next line.
        let joined = if i < last {
            piece
                .strip_suffix("\\\r")
                .or_else(|| piece.strip_suffix('\\'))
        } else {
            None
        };
        current.push_str(joined.unwrap_or(piece));
        if joined.is_some() {
            continue;
        }
        let line = current.trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        if !line.is_empty() {
            out.push((start, line.to_owned()));
        }
        current.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(input: &str) -> Vec<String> {
        process(input).into_iter().map(|(_, line)| line).collect()
    }

    #[test]
    fn test_line_continuation() {
        let input = "build \\\n  --jobs=4\nbuild --verbose_failures";
        let result = texts(input);
        assert_eq!(result, vec!["build   --jobs=4", "build --verbose_failures"]);
    }

    #[test]
    fn test_crlf_continuation() {
        let input = "build \\\r\n  --jobs=4";
        let result = texts(input);
        assert_eq!(result, vec!["build   --jobs=4"]);
    }

    #[test]
    fn test_empty_lines_dropped() {
        let input = "build --jobs=4\n\n  \nbuild --verbose_failures";
        let result = texts(input);
        assert_eq!(result, vec!["build --jobs=4", "build --verbose_failures"]);
    }

    #[test]
    fn test_whitespace_stripped() {
        let input = "  build --jobs=4  \t";
        let result = texts(input);
        assert_eq!(result, vec!["build --jobs=4"]);
    }

    #[test]
    fn test_crlf_line_endings() {
        // CRLF without continuation: \r should be stripped from line ending
        let result = texts("build --jobs=4\r\n");
        assert_eq!(result, vec!["build --jobs=4"]);
    }

    #[test]
    fn test_multiple_line_continuations() {
        // Chained \\ across 3 lines
        let input = "build \\\n  --jobs=4 \\\n  --verbose_failures";
        let result = texts(input);
        assert_eq!(result, vec!["build   --jobs=4   --verbose_failures"]);
    }

    #[test]
    fn each_line_numbered_where_it_starts() {
        let input = "# a comment\n\nstartup --x\nbuild \\\n  --jobs=4 \\\r\n  --y\nbuild --z\n";
        assert_eq!(
            process(input),
            vec![
                (1, "# a comment".to_owned()),
                (3, "startup --x".to_owned()),
                (4, "build   --jobs=4   --y".to_owned()),
                (7, "build --z".to_owned()),
            ]
        );
    }

    #[test]
    fn a_backslash_at_the_end_of_the_file_is_kept() {
        assert_eq!(
            process("build --x \\"),
            vec![(1, "build --x \\".to_owned())]
        );
    }
}
