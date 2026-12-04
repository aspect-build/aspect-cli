/// One rc line after joining its continuations: its `text`, and where each
/// physical line of it starts, as `(byte offset into text, 1-based line
/// number in the file)` in order.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) text: String,
    pub(crate) starts: Vec<(usize, usize)>,
}

impl Line {
    /// The file line the byte at `offset` of `text` came from.
    pub(crate) fn line_at(&self, offset: usize) -> usize {
        self.starts
            .iter()
            .take_while(|(start, _)| *start <= offset)
            .last()
            .map(|(_, line)| *line)
            .unwrap_or(0)
    }
}

/// Join line continuations and strip whitespace, keeping where each physical
/// line starts in the joined text.
pub(crate) fn process(content: &str) -> Vec<Line> {
    let segments: Vec<&str> = content.split('\n').collect();
    let mut out = Vec::new();
    let mut pending = String::new();
    let mut starts: Vec<(usize, usize)> = Vec::new();
    for (i, segment) in segments.iter().enumerate() {
        let segment = segment.strip_suffix('\r').unwrap_or(segment);
        starts.push((pending.len(), i + 1));
        // A trailing `\` joins the next line, when there is one.
        if i + 1 < segments.len()
            && let Some(head) = segment.strip_suffix('\\')
        {
            pending.push_str(head);
            continue;
        }
        pending.push_str(segment);
        let trimmed_start = pending.len()
            - pending
                .trim_start_matches(|c| c == ' ' || c == '\t' || c == '\r')
                .len();
        let text = pending.trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        if !text.is_empty() {
            out.push(Line {
                text: text.to_owned(),
                starts: starts
                    .iter()
                    .map(|(at, line)| (at.saturating_sub(trimmed_start), *line))
                    .collect(),
            });
        }
        pending.clear();
        starts.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(input: &str) -> Vec<String> {
        process(input).into_iter().map(|line| line.text).collect()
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
    fn each_byte_maps_to_its_physical_line() {
        let input = "# c\nbuild \\\n  --jobs=4\n\ncommon --x\r\n";
        let lines = process(input);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["# c", "build   --jobs=4", "common --x"]);
        assert_eq!(lines[0].line_at(0), 1);
        let build = &lines[1];
        assert_eq!(build.line_at(0), 2);
        assert_eq!(build.line_at(build.text.find("--jobs").unwrap()), 3);
        assert_eq!(lines[2].line_at(0), 5);
    }

    #[test]
    fn test_multiple_line_continuations() {
        // Chained \\ across 3 lines
        let input = "build \\\n  --jobs=4 \\\n  --verbose_failures";
        let result = texts(input);
        assert_eq!(result, vec!["build   --jobs=4   --verbose_failures"]);
    }
}
