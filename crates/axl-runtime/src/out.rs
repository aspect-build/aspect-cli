//! Console writes that survive a closed pipe.
//!
//! `println!` / `eprintln!` panic when the write fails, and a closed reader is
//! the common case: `aspect build … | head`, or a CI assertion piping into
//! `grep -q`, closes the pipe as soon as it has what it wants. The panic aborts
//! the process mid-task, so nothing runs the task's terminal update and its
//! GitHub check run is left "running" until the API sweeper finalizes it as
//! DISCONNECTED.
//!
//! These macros discard the write error instead. Output past the close is lost
//! either way — nobody is reading it — but the process finishes its work,
//! reports its real result, and exits with its real code.
//!
//! For human-facing console output only. Anything a *program* consumes — a
//! credential-helper response, a machine-readable dump — must propagate the
//! failure rather than report success on output nobody received.
//!
//! AXL `print()` goes through [`TolerantPrintHandler`], which on a person's
//! terminal ([`terminal_links`]) also writes a line's URLs and paths to files
//! that exist as links, as Bazel's console does.
//!
//! What these macros, `print()`, AXL's `ctx.std.io.stdout` and `stderr`, and
//! Bazel's console write is also copied to the task history's `output.log`
//! and `output.ansi` ([`keep_output`]), for a task that keeps a history
//! (any task but one that sets `task(keep_history = False)`).
//!
//! `ansi.unlinked`'s markers ([`bazel::console::links::UNLINKED_START`])
//! never reach a stream or those files: every writer here takes them out of
//! what it writes. Its copy keeps them, with what is written to stdout and
//! by AXL's `ctx.std.io` marked too (neither is ever linked), consecutive
//! writes as one span ([`append_copy`]), and the task's files remember
//! where the marked text is in `output.ansi`, a run of lines one span, so
//! text read back from it in this process ([`output_ansi_since`]) is
//! marked again and stays unlinked when a screen's dump links it.

/// `println!` that ignores a failed write (notably a closed pipe), and copies
/// the line to the task's output as stdout's are ([`copy_std`]).
#[macro_export]
macro_rules! outln {
    () => {{
        $crate::out!("\n");
    }};
    ($($arg:tt)*) => {{
        $crate::out!("{}\n", format_args!($($arg)*));
    }};
}

/// Write `bytes` to stdout (1) or stderr (2) as one unit, its target held
/// against every other writer there (see [`axl_types::terminal`]), without
/// `unlinked`'s markers, and copy them as given to the task's output
/// ([`copy_std`]) under the same turn.
pub fn write_std(fd: i32, bytes: &[u8]) -> std::io::Result<()> {
    write_std_copying(fd, &bazel::console::links::strip_unlinked(bytes), bytes)
}

/// Write the CI log command `command` to `fd` at a line's start, a newline
/// first where the target may be mid-line, decided under the write's own
/// turn ([`axl_types::terminal::write_std_at_line_start`]). The task's output
/// gets `recorded` in the command's place, after that newline where it ends
/// a line of the CLI's own (a line an untracked child left was never copied):
/// the command is for the CI log, and a history replayed in a later step
/// (`aspect history info`) must not repeat it.
pub fn write_ci_command(fd: i32, command: &[u8], recorded: &[u8]) -> std::io::Result<()> {
    axl_types::terminal::write_std_at_line_start(fd, command, |_, own| {
        let mut copied = if own { b"\n".to_vec() } else { Vec::new() };
        copied.extend_from_slice(recorded);
        copy_std(fd, &copied)
    })
}

/// [`write_std`] of `shown`, with `copied` copied in its place.
fn write_std_copying(fd: i32, shown: &[u8], copied: &[u8]) -> std::io::Result<()> {
    axl_types::terminal::write_std(fd, shown, || copy_std(fd, copied))
}

/// `print!` that ignores a failed write (notably a closed pipe), and copies
/// the text to the task's output as stdout's is ([`copy_std`]).
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => {{
        let text = format!($($arg)*);
        let _ = $crate::out::write_std(1, text.as_bytes());
    }};
}

/// `eprintln!` that ignores a failed write (notably a closed pipe), and
/// copies the line to the task's output ([`write_std`]).
#[macro_export]
macro_rules! errln {
    () => {{
        $crate::errln!("");
    }};
    ($($arg:tt)*) => {{
        let text = format!("{}\n", format_args!($($arg)*));
        let _ = $crate::out::write_std(2, text.as_bytes());
    }};
}

/// The most each of a task's output files keeps.
const MAX_OUTPUT_LOG: u64 = 64 * 1024 * 1024;

/// The most of an unended line the output files hold back for the rest of it.
const MAX_PENDING: usize = 64 * 1024;

/// The most output kept from before a task's files open ([`keep_output`]).
const MAX_EARLY: usize = 64 * 1024;

/// The most spans of `unlinked` text a task's files remember
/// ([`OutputLog::unlinked`]), each a run of unlinked lines that linked
/// text ends, however many colours it has; past it the oldest go, and text
/// read back from that far up is linked as any other.
const MAX_UNLINKED_SPANS: usize = 1 << 16;

/// The file a task's history keeps its output in as plain text.
pub const OUTPUT_LOG: &str = "output.log";

/// The file a task's history keeps its output in with its colour.
pub const OUTPUT_ANSI: &str = "output.ansi";

/// Copy what AXL's `ctx.std.io.stdout` and `stderr` write as this process's
/// own output is copied, as `unlinked` text, since only `print()` links
/// ([`copy_unlinked`]): before a task's files open, to what they get
/// first; and write it without `unlinked`'s markers. Called once at
/// start-up.
pub fn copy_axl_output() {
    axl_types::stream::copy_output_to(copy_unlinked, bazel::console::links::strip_unlinked);
}

/// One of the task's output files.
struct LogFile {
    name: &'static str,
    path: std::path::PathBuf,
    file: std::fs::File,
    written: u64,
    /// Whether it has stopped at the cap.
    full: bool,
    /// What it holds, in bytes and line ends, while it is known
    /// ([`LogFile::count`]): the file empty when opened, every write
    /// whole.
    count: Option<(u64, u64)>,
}

impl LogFile {
    fn open(dir: &std::path::Path, name: &'static str) -> std::io::Result<LogFile> {
        let path = dir.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path)?;
        let empty = file.metadata().is_ok_and(|m| m.len() == 0);
        Ok(LogFile {
            name,
            path,
            file,
            written: 0,
            full: false,
            count: empty.then_some((0, 0)),
        })
    }

    /// Write `text`, or as much of it as fits under `cap`, cut at a line's
    /// end (else where no escape or character is split), then a note.
    fn write(&mut self, text: &[u8], cap: u64) {
        if self.full || text.is_empty() {
            return;
        }
        let room = cap.saturating_sub(self.written);
        if (text.len() as u64) < room {
            self.written += text.len() as u64;
            self.append(text);
            return;
        }
        let fits = &text[..room as usize];
        let cut = match fits.iter().rposition(|&b| b == b'\n') {
            Some(i) => i + 1,
            None => safe_cut(fits, fits.len()),
        };
        self.written += cut as u64;
        self.full = true;
        self.append(&text[..cut]);
        let note = format!("\n... {} stops here: {} MiB\n", self.name, cap >> 20);
        self.append(note.as_bytes());
    }

    /// Write `bytes` to the file, counted ([`LogFile::count`]); a write
    /// that fails leaves the file uncounted.
    fn append(&mut self, bytes: &[u8]) {
        use std::io::Write as _;
        let wrote = self.file.write_all(bytes);
        self.count = match (self.count, wrote) {
            (Some((size, ends)), Ok(())) => Some((
                size + bytes.len() as u64,
                ends + bytes.iter().filter(|&&b| b == b'\n').count() as u64,
            )),
            _ => None,
        };
    }
}

/// How many bytes `output.ansi` holds and how many line ends are among them,
/// as this process wrote it for the task files of `generation`
/// ([`keep_output`]); None for another generation's, or a file this process
/// did not write whole (it held something when opened, or a write failed).
/// After [`flush_output`], for the task's end: what is written after is
/// appended past it, so a reader counts the lines from there on only.
pub fn output_ansi_count(generation: u64) -> Option<(u64, u64)> {
    let copies = OUTPUT.lock().ok()?;
    let log = copies.log.as_ref()?;
    (log.generation == generation)
        .then_some(log.ansi.count)
        .flatten()
}

/// The largest index at most `at` that splits no escape sequence and no
/// UTF-8 character of `b`, one left unfinished at its end included.
fn safe_cut(b: &[u8], at: usize) -> usize {
    let at = at.min(b.len());
    safe_cut_from(b, last_escape_start(b, at), at)
}

/// Where in `b` the last escape sequence that can still be open at `at`
/// starts, `at` with none: the last ESC before it, but one that is a
/// string's terminator (`ESC \`), or the byte just before `at`, which may
/// start one, belongs to an escape further back.
fn last_escape_start(b: &[u8], at: usize) -> usize {
    let mut from = at;
    while let Some(p) = b[..from].iter().rposition(|&c| c == 0x1b) {
        let ends_string = p + 1 >= at || b[p + 1] == b'\\';
        from = p;
        if !ends_string {
            break;
        }
    }
    from
}

/// [`safe_cut`], where no escape sequence that starts before `from` (a
/// boundary between segments) is still open at `at`: `b` is read for one
/// from `from` on, to the segment `at` is in, so a cut near the end of a
/// long line is cheap.
fn safe_cut_from(b: &[u8], from: usize, at: usize) -> usize {
    let mut at = at.min(b.len());
    let mut i = from.min(at);
    for (is_escape, seg) in bazel::console::ansi::segments(&b[i..]) {
        let end = i + seg.len();
        if end > at || (end == at && is_escape && !escape_ended(seg)) {
            if is_escape {
                at = i;
            }
            break;
        }
        i = end;
    }
    for lead in at.saturating_sub(3)..at {
        let len = match b[lead] {
            0xF0.. => 4,
            0xE0.. => 3,
            0xC0.. => 2,
            _ => continue,
        };
        if lead + len > at {
            return lead;
        }
    }
    at
}

/// Whether `seg`, an escape sequence, has its end, rather than the bytes
/// that finish it still to come.
fn escape_ended(seg: &[u8]) -> bool {
    match seg.get(1) {
        None => false,
        Some(b'[') => seg.len() > 2 && seg.last().is_some_and(|b| (0x40..=0x7e).contains(b)),
        Some(b']' | b'P' | b'X' | b'^' | b'_') => {
            seg.ends_with(b"\x07") || (seg.len() > 3 && seg.ends_with(b"\x1b\\"))
        }
        // An nF escape (`ESC ( B`): intermediates, then its final byte.
        Some(0x20..=0x2f) => seg.last().is_some_and(|b| (0x30..=0x7e).contains(b)),
        Some(_) => true,
    }
}

/// The smallest index at least `at` where `b` starts no further inside an
/// escape sequence or a UTF-8 character.
fn safe_start(b: &[u8], at: usize) -> usize {
    let mut i = 0;
    let mut at = at;
    for (is_escape, seg) in bazel::console::ansi::segments(b) {
        if i + seg.len() > at {
            if is_escape && i < at {
                at = i + seg.len();
            }
            break;
        }
        i += seg.len();
    }
    while at < b.len() && b[at] & 0xC0 == 0x80 {
        at += 1;
    }
    at
}

/// One writer's lines on their way to the files: this process's own
/// writes, or Bazel's console's.
#[derive(Default, Clone)]
struct Stream {
    /// Its line written so far without its end, kept until it ends so a
    /// carriage return, an escape or a secret split across writes is
    /// handled whole.
    pending: Vec<u8>,
    /// Where in `pending` the end of the last `unlinked` copy is
    /// ([`append_copy`]), while nothing has been copied after it.
    unlinked_end: Option<usize>,
    /// Its colour as its last line left it.
    style: Style,
}

impl Stream {
    /// What of `pending` can be written: its whole lines, or all of it with
    /// `all`, or, past [`MAX_PENDING`] and `keep`, all but its last `keep`
    /// shown bytes ([`before_shown`]) and at least its last `keep` bytes, a
    /// secret (as written or as shown) or an escape it would split held back
    /// too. The character or escape a line begins with that the cut falls in
    /// is written whole instead (all of the line if the escape is still open),
    /// so less can be held back. What is held back is no longer than
    /// [`MAX_PENDING`] and `keep` together, a secret or an escape across that
    /// point aside, so a secret whose parts more than that keeps apart
    /// (escapes, or control characters the files drop) can be split. The
    /// secrets the cut would split are found once, those that overlap as one
    /// ([`secret_spans`]); when the line begins with them, the cut is made
    /// after them instead, and a secret still arriving that overlaps the last
    /// of them can be split.
    fn take(&mut self, secrets: &[String], all: bool) -> Option<Vec<u8>> {
        self.take_with(secrets, all, false)
    }

    /// [`Stream::take`], for XML with `xml`: a secret is held back too
    /// where character references spell it ([`xml_hits`]), each of its
    /// bytes as many as [`MAX_REFERENCE`].
    fn take_with(&mut self, secrets: &[String], all: bool, xml: bool) -> Option<Vec<u8>> {
        let longest = secrets.iter().map(|s| s.len()).max().unwrap_or(1);
        let keep = if xml {
            longest * MAX_REFERENCE
        } else {
            longest
        } - 1;
        let end = match self.pending.iter().rposition(|&b| b == b'\n') {
            _ if all => self.pending.len(),
            Some(i) => i + 1,
            // Past what is kept back too, so a long secret is still held
            // whole.
            None if self.pending.len() > MAX_PENDING + keep => {
                let floor = self.pending.len() - (MAX_PENDING + keep);
                let at = before_shown(&self.pending, keep)
                    .min(self.pending.len() - keep)
                    .max(floor);
                // Past the character or escape the line begins with, which is
                // written whole; all of the line if the escape is still open.
                let cut = match safe_cut(&self.pending, at) {
                    0 => safe_start(&self.pending, at),
                    cut => cut,
                };
                if cut == self.pending.len() {
                    cut
                } else {
                    let spans = secret_spans(&self.pending, secrets, xml);
                    let within = |at: usize| spans.iter().find(|s| s.start < at && at < s.end);
                    match within(cut) {
                        None => cut,
                        Some(span) if span.start > 0 => span.start,
                        // The line begins with the secrets it would split:
                        // after them instead.
                        Some(span) => {
                            let mut at = safe_start(&self.pending, span.end);
                            while let Some(span) = within(at) {
                                at = safe_start(&self.pending, span.end);
                            }
                            at
                        }
                    }
                }
            }
            None => return None,
        };
        if end == 0 {
            return None;
        }
        self.unlinked_end = self.unlinked_end.and_then(|at| at.checked_sub(end));
        Some(self.pending.drain(..end).collect())
    }
}

/// Where in `b` its last `keep` shown bytes begin: its escape sequences
/// (`unlinked`'s markers among them) and the control characters the files
/// drop ([`shows`]) are not counted, so what is held back holds as much of
/// the text as shown as a secret could begin, however many of them split it.
/// Where its first run of text begins when it shows fewer, and its end when
/// it has no text or there are none to keep.
fn before_shown(b: &[u8], keep: usize) -> usize {
    if keep == 0 {
        return b.len();
    }
    let mut texts = vec![];
    let mut at = 0;
    for (escape, seg) in bazel::console::ansi::segments(b) {
        if !escape {
            texts.push(at..at + seg.len());
        }
        at += seg.len();
    }
    let mut left = keep;
    let mut first = b.len();
    for text in texts.into_iter().rev() {
        let seg = &b[text.clone()];
        for i in (0..seg.len()).rev() {
            if shows(seg, i) {
                left -= 1;
                if left == 0 {
                    return text.start + i;
                }
            }
        }
        first = text.start;
    }
    first
}

/// Whether byte `i` of `seg`, a run of text, is shown in the output files:
/// not a control character they drop ([`dropped`]), C1's two bytes included.
fn shows(seg: &[u8], i: usize) -> bool {
    match seg[i] {
        b'\t' => true,
        b if b < b' ' || b == 0x7f => false,
        0xc2 => !matches!(seg.get(i + 1), Some(0x80..=0x9f)),
        0x80..=0x9f => !(i > 0 && seg[i - 1] == 0xc2),
        _ => true,
    }
}

/// Where in `b` its secrets are, as written, as its text shows them (its
/// escape sequences and the control characters the files drop skipped),
/// and with `xml` as character references spell them: sorted spans, those
/// that overlap joined. A byte that is not UTF-8 is read as U+FFFD, which no
/// secret holds, so each valid run is looked in alone for references.
fn secret_spans(b: &[u8], secrets: &[String], xml: bool) -> Vec<std::ops::Range<usize>> {
    use bazel::bes::redact::redaction_ranges;
    let mut hits = redaction_ranges(b, secrets);
    let mut shown = Vec::with_capacity(b.len());
    let mut written_at = Vec::with_capacity(b.len());
    let mut i = 0;
    for (escape, seg) in bazel::console::ansi::segments(b) {
        if !escape {
            for (j, &byte) in seg.iter().enumerate() {
                if shows(seg, j) {
                    shown.push(byte);
                    written_at.push(i + j);
                }
            }
        }
        i += seg.len();
    }
    hits.extend(
        redaction_ranges(&shown, secrets)
            .into_iter()
            .map(|r| written_at[r.start]..written_at[r.end - 1] + 1),
    );
    if xml {
        let mut offset = 0;
        for chunk in b.utf8_chunks() {
            hits.extend(
                xml_hits(chunk.valid(), secrets)
                    .into_iter()
                    .map(|h| offset + h.start..offset + h.end),
            );
            offset += chunk.valid().len() + chunk.invalid().len();
        }
    }
    hits.sort_by_key(|h| h.start);
    let mut spans: Vec<std::ops::Range<usize>> = vec![];
    for hit in hits {
        match spans.last_mut() {
            Some(last) if hit.start < last.end => last.end = last.end.max(hit.end),
            _ => spans.push(hit),
        }
    }
    spans
}

/// How many of `unlinked`'s spans `bytes` leaves open: a start it never
/// ends, an end with none open ignored.
fn open_unlinked(bytes: &[u8]) -> usize {
    use bazel::console::links::{UNLINKED_END, UNLINKED_START};
    let mut open = 0usize;
    let mut i = 0;
    while let Some(at) = bytes[i..].windows(2).position(|w| w == b"\x1b_") {
        let rest = &bytes[i + at..];
        if rest.starts_with(UNLINKED_START) {
            open += 1;
        } else if rest.starts_with(UNLINKED_END) {
            open = open.saturating_sub(1);
        }
        i += at + 2;
    }
    open
}

/// Append a write's copy, `bytes`, to `buf`, closing the spans of
/// `unlinked` text it leaves open, as the linker does at a record's end.
/// With `unlinked`, as `unlinked` text: joined to the span the last
/// unlinked copy left at `end` (its end marker taken out), so consecutive
/// writes make one span and a character or escape split between them is
/// whole again; its end marker goes before a character or escape the
/// copy leaves unfinished, never inside one. `end` is where that marker
/// is now, None after any other copy.
fn append_copy(buf: &mut Vec<u8>, end: &mut Option<usize>, bytes: &[u8], unlinked: bool) {
    use bazel::console::links::{UNLINKED_END, UNLINKED_START};
    let open = open_unlinked(bytes);
    if !unlinked {
        *end = None;
        buf.extend_from_slice(bytes);
        buf.extend(UNLINKED_END.repeat(open));
        return;
    }
    // Where this span's text starts, or what the last copy left unfinished:
    // no escape before it is open.
    let from = match end.take() {
        Some(at) if buf[at..].starts_with(UNLINKED_END) => {
            buf.drain(at..at + UNLINKED_END.len());
            at
        }
        _ => {
            buf.extend_from_slice(UNLINKED_START);
            buf.len()
        }
    };
    buf.extend_from_slice(bytes);
    let at = safe_cut_from(buf, from, buf.len());
    buf.splice(at..at, UNLINKED_END.repeat(open + 1));
    *end = Some(at);
}

/// Where this process copies what it writes to its stdout and stderr: the
/// task history's `output.log` and `output.ansi`; see [`keep_output`].
struct OutputLog {
    /// Which [`keep_output`] this is, for [`flush_output`].
    generation: u64,
    plain: LogFile,
    ansi: LogFile,
    /// The most each file keeps.
    cap: u64,
    secrets: Vec<String>,
    /// This process's own writes.
    task: Stream,
    /// Bazel's console's lines.
    console: Stream,
    /// The colour `output.ansi` leaves set.
    emitted: Style,
    /// Where in `output.ansi` the `unlinked` text is, sorted: the file
    /// keeps no markers, and its readers in this process put them back
    /// ([`with_unlinked`]).
    unlinked: std::collections::VecDeque<std::ops::Range<u64>>,
    /// Whether what `output.ansi` has after the last of `unlinked` shows
    /// nothing ([`shows_nothing`]), so the next span joins it.
    unlinked_open: bool,
}

/// Where this process's output is copied: the task's files, or before
/// they open, what they get first.
struct Copies {
    log: Option<OutputLog>,
    early: Early,
}

impl Default for Copies {
    fn default() -> Self {
        Copies::new()
    }
}

impl Copies {
    const fn new() -> Self {
        Copies {
            log: None,
            early: Early {
                bytes: vec![],
                unlinked_end: None,
            },
        }
    }

    /// Copy to `log` from now on, what was written before first.
    fn keep(&mut self, mut log: OutputLog) {
        let (bytes, end) = self.early.take();
        log.push_kept(&bytes, end);
        if let Some(mut earlier) = self.log.replace(log) {
            earlier.flush();
        }
    }

    fn begin_early(&mut self) {
        if let Some(mut log) = self.log.take() {
            log.flush();
        }
    }

    /// Copy `bytes`, Bazel's console's with `console`, else the task's,
    /// as `unlinked` text with `unlinked` ([`append_copy`]).
    fn copy(&mut self, bytes: &[u8], console: bool, unlinked: bool) {
        match self.log.as_mut() {
            Some(log) if console => log.push_console(bytes),
            Some(log) if unlinked => log.push_unlinked(bytes),
            Some(log) => log.push(bytes),
            None => self.early.push(bytes, unlinked),
        }
    }
}

static OUTPUT: std::sync::Mutex<Copies> = std::sync::Mutex::new(Copies::new());

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The newest [`MAX_EARLY`] bytes written before a task's files open: the
/// banner and the task's header, printed before its history begins.
struct Early {
    bytes: Vec<u8>,
    /// [`Stream::unlinked_end`] for `bytes`.
    unlinked_end: Option<usize>,
}

impl Early {
    /// Copy `bytes` ([`append_copy`]), the oldest going past [`MAX_EARLY`]
    /// to a line's start; a span of `unlinked` text the cut opened is
    /// started again where what is kept begins.
    fn push(&mut self, bytes: &[u8], unlinked: bool) {
        append_copy(&mut self.bytes, &mut self.unlinked_end, bytes, unlinked);
        if self.bytes.len() > MAX_EARLY {
            let mut cut = self.bytes.len() - MAX_EARLY;
            // From a line's start, so no escape the cut split shows as text;
            // else past any escape or character it splits.
            cut = match self.bytes[cut..].iter().position(|&b| b == b'\n') {
                Some(i) => cut + i + 1,
                None => safe_start(&self.bytes, cut),
            };
            let open = open_unlinked(&self.bytes[..cut]);
            let reopened = bazel::console::links::UNLINKED_START.repeat(open);
            self.bytes.splice(..cut, reopened.iter().copied());
            self.unlinked_end = self
                .unlinked_end
                .and_then(|at| at.checked_sub(cut))
                .map(|at| at + reopened.len());
        }
    }

    /// What it holds, and its [`Stream::unlinked_end`].
    fn take(&mut self) -> (Vec<u8>, Option<usize>) {
        (std::mem::take(&mut self.bytes), self.unlinked_end.take())
    }
}

/// Copy what this process writes to its stdout and stderr from now on to
/// `dir` (the task history's entry): its own lines, `print()`'s, AXL's
/// `ctx.std.io.stdout` and `stderr`, and Bazel's console as the console
/// forwards it, but not what a child writes to a stream it inherited (a
/// build without a console processor writes to the terminal itself). What
/// was written before (the banner, the task's header; see [`begin_early`])
/// comes first, its newest [`MAX_EARLY`] bytes. The files are kept until
/// the next task's [`begin_early`], so what is printed after the task ends
/// is in them too. Returns which this is, for [`flush_output`].
///
/// Both files keep each line as it settled, column by column as a
/// terminal shows it: a carriage return or a backspace moves back along the
/// line, what is written then overwrites what was there (a wide character
/// two columns, a combining mark joining the one before), a tab spans to
/// the next stop of 8 and is kept as a tab unless written over in part
/// (then spaces), the cursor moves along the line (`ESC [ C`, `D`, `G`, no
/// further than [`MAX_COLUMN`]), and an erase in line (`ESC [ K`) erases.
/// A line nothing moves back over is written as it is, cell by cell only
/// otherwise. Lines a
/// cursor movement up or an erase of the screen removed are kept: this is
/// no terminal. An unended line past [`MAX_PENDING`] is written in parts, a
/// carriage return in one overwriting only that part, and a secret whose
/// parts more than [`MAX_PENDING`] bytes of escapes or of the control
/// characters the files drop keep apart, or one still arriving that overlaps
/// a secret the part ends with, can be written unredacted
/// ([`Stream::take`]).
/// `secrets` (the run's secret values: its secret flags' and its typed
/// variables', those
/// [`task_record::scrubs`](crate::engine::task_record::scrubs)) are
/// redacted, and noted as the run's ([`add_secrets`]), so all it shows is
/// redacted of them too; each file stops at [`MAX_OUTPUT_LOG`]. [`OUTPUT_LOG`] is
/// plain text, every escape and control character (C1 included) but tab
/// and newline dropped. [`OUTPUT_ANSI`] is the same text with its colour
/// (SGR, `ESC [ ... m`). A secret is found in the plain text, so one split
/// by a colour change is redacted too, `<REDACTED>` in the colour of its
/// first character.
pub fn keep_output(dir: &std::path::Path, secrets: Vec<String>) -> std::io::Result<u64> {
    add_secrets(secrets.iter().cloned());
    let log = OutputLog::open(dir, secrets)?;
    let generation = log.generation;
    if let Ok(mut copies) = OUTPUT.lock() {
        copies.keep(log);
    }
    copy_axl_output();
    Ok(generation)
}

/// Stop copying to the last task's files: what is written from now on is
/// the next task's ([`keep_output`]), its header first.
pub fn begin_early() {
    if let Ok(mut copies) = OUTPUT.lock() {
        copies.begin_early();
    }
}

/// Copy `bytes`, as written to stderr (stdout's go through [`copy_std`]),
/// or kept without writing (a terminal-only tip while a screen holds the
/// terminal), to the task's output files, a line at a time (an unended one
/// held back, up to [`MAX_PENDING`], until it ends or [`flush_output`]),
/// a span of `unlinked` text they leave open closed after them
/// ([`append_copy`]); before [`keep_output`], to what it writes first.
/// Exactly once: the CLI's own
/// writes by their writer, routed past a screen's capture
/// ([`axl_types::terminal`]); what the capture reads (stray writers, a
/// child given the CLI's stdout) by the capture.
pub fn copy_only(bytes: &[u8]) {
    if let Ok(mut copies) = OUTPUT.lock() {
        copies.copy(bytes, false, false);
    }
}

/// [`copy_only`] of `bytes` as written to `fd`: stdout's as `unlinked`
/// text ([`copy_unlinked`]), since nothing written there is ever linked.
pub fn copy_std(fd: i32, bytes: &[u8]) {
    match fd {
        1 => copy_unlinked(bytes),
        _ => copy_only(bytes),
    }
}

/// [`copy_only`] of `bytes` as `unlinked` text: written unlinked, they
/// stay so where text read back from the task's files is linked (a
/// screen's dump). Consecutive copies share one span, so a write cut
/// anywhere, inside a character or an escape too, reads back whole
/// ([`append_copy`]).
pub fn copy_unlinked(bytes: &[u8]) {
    if let Ok(mut copies) = OUTPUT.lock() {
        copies.copy(bytes, false, true);
    }
}

/// While a screen of its own holds the terminal its capture reads what
/// reaches fds 1 and 2 (stray writers, a child given the CLI's stdout) and
/// copies it ([`copy_std`]); the CLI's own writes are routed past it then,
/// copied by their writers. A forwarder that wrote into the capture leaves
/// its bytes to it. Off before the descriptors are put back and on only
/// once both are captured.
static CAPTURE_COPIES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a screen's capture copies stdout and stderr ([`CAPTURE_COPIES`]).
pub fn set_capture_copies(on: bool) {
    CAPTURE_COPIES.store(on, std::sync::atomic::Ordering::SeqCst);
}

/// Whether a screen's capture copies stdout and stderr now: a writer to fd
/// 1 or 2 that copies its own bytes leaves them to it then.
pub fn capture_copies() -> bool {
    CAPTURE_COPIES.load(std::sync::atomic::Ordering::SeqCst)
}

/// How many bytes `output.ansi` holds now: where a dump of what follows
/// starts ([`output_ansi_since`]). None without the task's files.
pub fn output_ansi_mark() -> Option<u64> {
    let copies = OUTPUT.lock().ok()?;
    copies.log.as_ref().map(|log| log.ansi.written)
}

/// `output.ansi` from `mark` on, its unended lines (the task's, then the
/// console's, each on a line of its own) at its end, and the file's path;
/// None without the task's files or when it cannot be read. Its `unlinked`
/// text is marked again ([`with_unlinked`]).
pub fn output_ansi_since(mark: u64) -> Option<(Vec<u8>, std::path::PathBuf)> {
    let copies = OUTPUT.lock().ok()?;
    let log = copies.log.as_ref()?;
    Some((log.ansi_since(mark)?, log.ansi.path.clone()))
}

impl OutputLog {
    /// [`output_ansi_since`]'s bytes, for this log.
    fn ansi_since(&self, mark: u64) -> Option<Vec<u8>> {
        use std::io::{Read as _, Seek as _};
        let log = self;
        let mut file = std::fs::File::open(&log.ansi.path).ok()?;
        let end = log.ansi.written;
        file.seek(std::io::SeekFrom::Start(mark.min(end))).ok()?;
        let mut text = vec![];
        file.take(end.saturating_sub(mark))
            .read_to_end(&mut text)
            .ok()?;
        let start = mark.min(end);
        let mut emitted = log.emitted;
        let mut tails = 0;
        let mut tail_spans = vec![];
        for stream in [&log.task, &log.console] {
            let mut stream = stream.clone();
            let (_, ansi, unlinked) = render(
                &stream.pending,
                &mut stream.style,
                &mut emitted,
                &log.secrets,
            );
            // The task's and the console's unended lines are two lines.
            if !ansi.is_empty() {
                if tails > 0 {
                    text.push(b'\n');
                }
                tails += 1;
                let at = text.len();
                text.extend_from_slice(&ansi);
                let file = (end - start) as usize;
                for span in unlinked {
                    add_span(
                        &mut tail_spans,
                        &text[file..],
                        at - file + span.start..at - file + span.end,
                    );
                }
            }
        }
        let spans = log.unlinked_spans(end, end, &tail_spans);
        Some(with_unlinked(text, start, &spans))
    }
}

/// Where `output.ansi` is, for a line naming it when it cannot be dumped.
pub fn output_ansi_path() -> Option<std::path::PathBuf> {
    let copies = OUTPUT.lock().ok()?;
    copies.log.as_ref().map(|log| log.ansi.path.clone())
}

/// The run's secret values ([`add_secrets`]). One process-wide set, never
/// emptied: a process runs one task, and its secrets stay its secrets.
/// The TUI, which runs many, adds none of its children's: each child keeps
/// its own (`Child::secrets`). Unit tests share the process, so one that
/// adds a secret makes it every later test's too; each picks values of its
/// own.
static SECRETS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Note values the run must show nowhere, each once and only those
/// [`crate::engine::task_record::scrubs`] scrubs (a shorter one would
/// match too much that is not it): its typed variables' (as soon as the
/// CLI starts), its secret flags' (once its flags are read) and its
/// record's ([`keep_output`]). What everything the run shows is redacted
/// of ([`secrets`]), whether or not it keeps a history entry.
pub fn add_secrets(values: impl IntoIterator<Item = String>) {
    let mut kept = SECRETS.lock().unwrap_or_else(|p| p.into_inner());
    for v in values {
        if crate::engine::task_record::scrubs(&v) && !kept.contains(&v) {
            kept.push(v);
        }
    }
}

/// The run's secret values, one set for the whole runtime: those the CLI
/// noted and those its output files are redacted of ([`keep_output`]
/// notes them too), each once, each long enough for
/// [`crate::engine::task_record::scrubs`].
pub fn secrets() -> Vec<String> {
    SECRETS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Where `output.ansi` is and the secrets its files redact, for a file
/// kept beside them and redacted alike ([`redact_shown`]).
pub fn kept_output() -> Option<(std::path::PathBuf, Vec<String>)> {
    let copies = OUTPUT.lock().ok()?;
    copies
        .log
        .as_ref()
        .map(|log| (log.ansi.path.clone(), log.secrets.clone()))
}

/// One stream's bytes on their way to a file of their own
/// (`Command.output_log(...)`), redacted of the run's [`secrets`] as the output
/// files are ([`redact_line`]). With no secrets they pass through as they come;
/// with some, a line is held until it ends (past [`MAX_PENDING`], all but what
/// could begin a secret), so one split across reads is found whole, unless
/// more than [`MAX_PENDING`] bytes of escapes keep its parts apart or it
/// overlaps a secret the part before it ends with ([`Stream::take`]). A line is
/// searched as written and, its escapes skipped, as shown; one with a byte that
/// is not UTF-8 is searched with each such byte as U+FFFD, and written so only
/// if a secret is found in it.
///
/// For XML ([`LogRedactor::xml`]), a secret is also found where XML's
/// character references spell it (`&amp;`, `&#39;`, `&#x27;`, in any mix),
/// and each is replaced by [`XML_REDACTED`], well formed in an attribute,
/// in text and in CDATA.
pub struct LogRedactor {
    stream: Stream,
    secrets: Vec<String>,
    xml: bool,
    redacted: bool,
}

/// What a secret in XML is replaced by: `<REDACTED>` would not be well
/// formed in an attribute or in text, and a marker ending in `]` could
/// close a CDATA section early.
pub const XML_REDACTED: &str = "(REDACTED)";

impl Default for LogRedactor {
    fn default() -> LogRedactor {
        LogRedactor::with(secrets())
    }
}

impl LogRedactor {
    fn with(secrets: Vec<String>) -> LogRedactor {
        LogRedactor {
            stream: Stream::default(),
            secrets,
            xml: false,
            redacted: false,
        }
    }

    /// For an XML file.
    fn xml(secrets: Vec<String>) -> LogRedactor {
        LogRedactor {
            xml: true,
            ..LogRedactor::with(secrets)
        }
    }

    /// Whether a secret was found in what was pushed so far.
    pub fn redacted(&self) -> bool {
        self.redacted
    }

    /// What of `bytes`, after what is held, can be written now.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.secrets.is_empty() {
            return bytes.to_vec();
        }
        self.stream.pending.extend_from_slice(bytes);
        self.take(false)
    }

    /// What is held, at the stream's end.
    pub fn finish(&mut self) -> Vec<u8> {
        self.take(true)
    }

    fn take(&mut self, all: bool) -> Vec<u8> {
        let Some(bytes) = self.stream.take_with(&self.secrets, all, self.xml) else {
            return Vec::new();
        };
        // A line at a time, so a byte that is not UTF-8 changes no other
        // line.
        let mut out = Vec::with_capacity(bytes.len());
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            let text = String::from_utf8_lossy(line);
            match redact_line(&text, &self.secrets, self.xml) {
                std::borrow::Cow::Owned(redacted) => {
                    self.redacted = true;
                    out.extend_from_slice(redacted.as_bytes());
                }
                std::borrow::Cow::Borrowed(_) => out.extend_from_slice(line),
            }
        }
        out
    }
}

/// `text` redacted of `secrets` as [`redact_shown`] redacts it, and also
/// as it is written, where escapes hide one; with `xml`, also where character
/// references spell it, each replaced by [`XML_REDACTED`]. Borrowed when
/// there is nothing to redact.
pub fn redact_line<'a>(text: &'a str, secrets: &[String], xml: bool) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let marker = if xml {
        XML_REDACTED
    } else {
        bazel::bes::redact::REDACTED
    };
    // Its line end aside, so an escape left open is not taken to hold it.
    if let Some(body) = text.strip_suffix('\n')
        && body.contains('\x1b')
    {
        return match redact_line(body, secrets, xml) {
            Cow::Borrowed(_) => Cow::Borrowed(text),
            Cow::Owned(mut redacted) => {
                redacted.push('\n');
                Cow::Owned(redacted)
            }
        };
    }
    let redacted = if text.contains('\x1b') {
        redact_escaped(text, secrets, marker)
    } else {
        redact_shown_as(text, secrets, marker)
    };
    if !xml {
        return redacted;
    }
    match redact_xml_references(&redacted, secrets) {
        Cow::Owned(more) => Cow::Owned(more),
        Cow::Borrowed(_) => redacted,
    }
}

/// `text`'s runs of text (`false`) and escape sequences (`true`), as
/// [`bazel::console::ansi::segments`] reads them but at character
/// boundaries: an escape that took the first byte of a character (`ESC`
/// and `é`) ends before it, and the character is text. An escape is at
/// least its ESC and a run of text ends at one or at the end, so none is
/// empty and they tile `text`.
fn char_segments(text: &str) -> Vec<(std::ops::Range<usize>, bool)> {
    let floor = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let mut segments = vec![];
    let mut offset = 0;
    for (escape, seg) in bazel::console::ansi::segments(text.as_bytes()) {
        segments.push((floor(offset)..floor(offset + seg.len()), escape));
        offset += seg.len();
    }
    segments
}

/// `text`, which holds an escape, redacted of `secrets` as shown and as written
/// at once. A file is read as it was written: a secret within an escape (a
/// link's target, a window's title), or one an escape swallowed the start of,
/// is not shown but is there. Both are found in `text` as it is, and each place
/// either finds, overlaps merged, is replaced once by `marker`, so neither
/// changes what the other reads. An escape a secret as written begins on (its
/// ESC or introducer), or begins within and runs past, goes with it; a whole
/// one only the shown text spans (a colour change) is kept, unless what it then
/// meets would spell a secret.
fn redact_escaped<'a>(
    text: &'a str,
    secrets: &[String],
    marker: &str,
) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    use std::ops::Range;
    let segments = char_segments(text);
    let mut visible = String::new();
    let mut at = vec![];
    for (range, escape) in &segments {
        if !escape {
            visible.push_str(&text[range.clone()]);
            at.extend(range.clone());
        }
    }
    // The index of the segment that holds byte `i`.
    let segment_of = |i: usize| segments.partition_point(|(seg, _)| seg.end <= i);
    let mut written = redactions(text, secrets);
    let mut overlapped = vec![false; segments.len()];
    for hit in &mut written {
        let first = segment_of(hit.start);
        // One that runs past its escape, or takes its introducer (which
        // would leave the rest of it to be read as text), takes it all.
        if let Some((seg, true)) = segments.get(first)
            && (seg.end < hit.end || hit.start <= seg.start + 1)
        {
            hit.start = seg.start;
            hit.end = hit.end.max(seg.end);
        }
        for (i, (seg, _)) in segments.iter().enumerate().skip(first) {
            if seg.start >= hit.end {
                break;
            }
            overlapped[i] = true;
        }
    }
    let mut hits: Vec<Range<usize>> = redactions(&visible, secrets)
        .into_iter()
        .map(|r| at[r.start]..at[r.end - 1] + 1)
        .chain(written.iter().cloned())
        .collect();
    if hits.is_empty() {
        return Cow::Borrowed(text);
    }
    hits.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = vec![];
    for hit in hits {
        match merged.last_mut() {
            Some(last) if hit.start <= last.end => last.end = last.end.max(hit.end),
            _ => merged.push(hit),
        }
    }
    // The line with each range replaced, and whether an escape was kept.
    let splice = |keep_escapes: bool| {
        let mut out = String::with_capacity(text.len());
        let mut kept = false;
        let mut from = 0;
        for range in &merged {
            out.push_str(&text[from..range.start]);
            out.push_str(marker);
            if keep_escapes {
                for (i, (seg, escape)) in segments.iter().enumerate().skip(segment_of(range.start))
                {
                    if seg.start >= range.end {
                        break;
                    }
                    if *escape
                        && range.start <= seg.start
                        && seg.end <= range.end
                        && !overlapped[i]
                        && escape_ended(text[seg.clone()].as_bytes())
                    {
                        out.push_str(&text[seg.clone()]);
                        kept = true;
                    }
                }
            }
            from = range.end;
        }
        out.push_str(&text[from..]);
        (out, kept)
    };
    let (out, kept) = splice(true);
    if !kept || redactions(&out, secrets).is_empty() {
        Cow::Owned(out)
    } else {
        Cow::Owned(splice(false).0)
    }
}

/// At least as many bytes as the longest character reference
/// [`xml_reference`] reads.
const MAX_REFERENCE: usize = 12;

/// `text` with each secret that XML's character references spell
/// ([`xml_hits`]) replaced, references and all, by [`XML_REDACTED`];
/// Borrowed when there is none.
fn redact_xml_references<'a>(text: &'a str, secrets: &[String]) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let hits = xml_hits(text, secrets);
    if hits.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for hit in hits {
        out.push_str(&text[from..hit.start]);
        out.push_str(XML_REDACTED);
        from = hit.end;
    }
    out.push_str(&text[from..]);
    Cow::Owned(out)
}

/// Where in `text` a secret is as XML reads it, its character references
/// (the five named ones, decimal and hex) read: sorted ranges of `text`
/// that do not overlap. Where each of its bytes came from is worked out
/// only when there is one.
fn xml_hits(text: &str, secrets: &[String]) -> Vec<std::ops::Range<usize>> {
    if !text.contains('&') {
        return vec![];
    }
    let read = |spans: Option<&mut Vec<(usize, usize)>>| {
        let mut spans = spans;
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        while at < text.len() {
            let (c, len) = xml_reference(&text[at..]).unwrap_or_else(|| {
                let c = text[at..].chars().next().unwrap_or_default();
                (c, c.len_utf8())
            });
            out.push(c);
            if let Some(spans) = spans.as_deref_mut() {
                spans.extend(std::iter::repeat_n((at, at + len), c.len_utf8()));
            }
            at += len;
        }
        out
    };
    if redactions(&read(None), secrets).is_empty() {
        return vec![];
    }
    let mut spans = Vec::with_capacity(text.len());
    let shown = read(Some(&mut spans));
    redactions(&shown, secrets)
        .into_iter()
        .map(|r| spans[r.start].0..spans[r.end - 1].1)
        .collect()
}

/// The character the reference at the start of `text` stands for, and the
/// reference's length: `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`,
/// `&#NN;` or `&#xHH;`.
fn xml_reference(text: &str) -> Option<(char, usize)> {
    let rest = text.strip_prefix('&')?;
    let end = rest.bytes().take(10).position(|b| b == b';')?;
    let name = &rest[..end];
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let (digits, radix) = match name.strip_prefix("#x").or_else(|| name.strip_prefix("#X"))
            {
                Some(hex) => (hex, 16),
                None => (name.strip_prefix('#')?, 10),
            };
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            char::from_u32(u32::from_str_radix(digits, radix).ok()?)?
        }
    };
    Some((c, end + 2))
}

/// Copy `from` to `to` redacted of the run's [`secrets`] as a
/// [`LogRedactor`] redacts a stream (one for XML with `xml`), if `from`
/// holds any: whether the copy was made. `from` is read once to look, and
/// again to copy only if it holds one; when it holds none, or the run has
/// no secrets (then `from` is not read at all), `to` is not made and `from`
/// is the file to use. `to` must not exist; its missing parents are made, and it
/// is readable by its owner only, and removed if the copy fails.
pub fn copy_redacted(
    from: &std::path::Path,
    to: &std::path::Path,
    xml: bool,
) -> std::io::Result<bool> {
    copy_redacted_with(from, to, xml, secrets())
}

fn copy_redacted_with(
    from: &std::path::Path,
    to: &std::path::Path,
    xml: bool,
    secrets: Vec<String>,
) -> std::io::Result<bool> {
    use std::io::{Read, Write};
    if secrets.is_empty() {
        return Ok(false);
    }
    let redactor = || {
        if xml {
            LogRedactor::xml(secrets.clone())
        } else {
            LogRedactor::with(secrets.clone())
        }
    };
    // Through `write` with what is redacted: whether a secret was found.
    // Only looking (no `write`), it stops at the first.
    let stream =
        |mut write: Option<&mut dyn FnMut(&[u8]) -> std::io::Result<()>>| -> std::io::Result<bool> {
            let mut src = std::fs::File::open(from)?;
            let mut r = redactor();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let out = r.push(&buf[..n]);
                match write.as_deref_mut() {
                    Some(write) => write(&out)?,
                    None if r.redacted() => return Ok(true),
                    None => {}
                }
            }
            let out = r.finish();
            if let Some(write) = write.as_deref_mut() {
                write(&out)?;
            }
            Ok(r.redacted())
        };
    if !stream(None)? {
        return Ok(false);
    }
    if let Some(dir) = to.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut dst = options.open(to)?;
    let copied = stream(Some(&mut |bytes| dst.write_all(bytes)));
    if copied.is_err() {
        let _ = std::fs::remove_file(to);
    }
    copied.map(|_| true)
}

/// `text` without its escape sequences, as a pipe shows it.
pub fn strip_escapes(text: &str) -> String {
    String::from_utf8_lossy(&bazel::console::ansi::strip(text.as_bytes())).into_owned()
}

/// `text` with each of `secrets` (those [`secrets`] gives) redacted as
/// the output files redact them: found in the text as shown, its escape
/// sequences skipped, so one a colour change splits is found too, and
/// replaced by `<REDACTED>`, the escapes inside it kept after the marker so
/// what follows keeps its colour. Borrowed when there is nothing to
/// redact. Text whose escapes split a character is searched as it is.
pub fn redact_shown<'a>(text: &'a str, secrets: &[String]) -> std::borrow::Cow<'a, str> {
    redact_shown_as(text, secrets, bazel::bes::redact::REDACTED)
}

/// [`redact_line`] of text cut at its end: what of a secret its last bytes
/// could begin is dropped too, as the rest of the secret is gone and what is
/// left would no longer be found. That is looked for in the text as shown (its
/// escapes, a cut one too, skipped, and with `xml` its character references
/// read), and as written, within an escape the cut left open or one that
/// swallowed a secret's first bytes (dropped too), but not as a whole escape's
/// final byte alone; a reference the cut split, and a U+FFFD a split character
/// became, are dropped first.
pub fn redact_cut(text: &str, secrets: &[String], xml: bool) -> String {
    let longest = secrets.iter().map(|s| s.len()).max().unwrap_or(0);
    if longest == 0 {
        return text.to_string();
    }
    let mut text = text.trim_end_matches('\u{FFFD}');
    if xml
        && let Some(i) = text.rfind('&')
        && !text[i..].contains([';', '\n'])
        && text.len() - i < MAX_REFERENCE
    {
        text = &text[..i];
    }
    let mut out: String = text
        .split_inclusive('\n')
        .map(|line| redact_line(line, secrets, xml))
        .collect();
    // The last line's tail that could hold a secret's start as shown (each
    // line is redacted alone, and an escape left open on one before would
    // hide it), with where each shown byte begins in `out`. It starts past
    // any escape it would cut, and grows until it shows enough: a
    // reference it cut reads as text, so as much again as one takes.
    let line = out.rfind('\n').map_or(0, |i| i + 1);
    let mut window = longest * MAX_REFERENCE + 4096;
    let (from, shown, starts) = loop {
        let from = line
            + safe_start(
                &out.as_bytes()[line..],
                (out.len() - line).saturating_sub(window),
            );
        let mut shown = String::new();
        let mut starts = vec![];
        for (seg, escape) in char_segments(&out[from..]) {
            if !escape {
                let part = &out[from + seg.start..from + seg.end];
                let mut at = 0;
                while at < part.len() {
                    let (c, len) = xml
                        .then(|| xml_reference(&part[at..]))
                        .flatten()
                        .unwrap_or_else(|| {
                            let c = part[at..].chars().next().unwrap_or_default();
                            (c, c.len_utf8())
                        });
                    shown.push(c);
                    starts.extend(std::iter::repeat_n(from + seg.start + at, c.len_utf8()));
                    at += len;
                }
            }
        }
        if from == line || shown.len() >= longest + MAX_REFERENCE {
            break (from, shown, starts);
        }
        window *= 2;
    };
    let begun = secrets
        .iter()
        .flat_map(|s| {
            (1..s.len())
                .filter(move |&k| s.is_char_boundary(k))
                .map(move |k| &s[..k])
        })
        .filter(|start| shown.ends_with(start))
        .map(str::len)
        .max()
        .unwrap_or(0);
    // And as written, for a secret's start an escape hides: within one
    // the cut left open, or one that swallowed its first bytes (dropped
    // with it). Not a whole escape's final byte alone.
    let written = secrets
        .iter()
        .flat_map(|s| {
            (1..s.len())
                .filter(move |&k| s.is_char_boundary(k))
                .map(move |k| &s[..k])
        })
        .filter(|start| out.ends_with(start))
        .map(str::len)
        .max()
        .unwrap_or(0);
    let mut end = out.len();
    if written > 0 {
        let begins = out.len() - written;
        for (seg, escape) in char_segments(&out[from..]) {
            let (at, seg_end) = (from + seg.start, from + seg.end);
            if begins < seg_end {
                end = match (escape, escape_ended(out[at..seg_end].as_bytes())) {
                    (true, true) if seg_end == out.len() && begins + 1 == seg_end => out.len(),
                    (true, true) => at,
                    _ => begins,
                };
                break;
            }
        }
    }
    if begun > 0 {
        end = end.min(starts[shown.len() - begun]);
    }
    out.truncate(end);
    out
}

/// [`redact_shown`] with `marker` in place of `<REDACTED>`.
fn redact_shown_as<'a>(
    text: &'a str,
    secrets: &[String],
    marker: &str,
) -> std::borrow::Cow<'a, str> {
    use bazel::console::ansi;
    use std::borrow::Cow;
    if secrets.is_empty() {
        return Cow::Borrowed(text);
    }
    // No escape: the text is as shown, matched as it is.
    if !text.contains('\x1b') {
        let hidden = redactions(text, secrets);
        if hidden.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut from = 0;
        for range in hidden {
            out.push_str(&text[from..range.start]);
            out.push_str(marker);
            from = range.end;
        }
        out.push_str(&text[from..]);
        return Cow::Owned(out);
    }
    // The text as shown, checked first: where in `text` each of its bytes
    // is only for text holding a secret.
    let shown: Option<String> = ansi::segments(text.as_bytes())
        .filter(|(is_escape, _)| !is_escape)
        .map(|(_, seg)| std::str::from_utf8(seg).ok())
        .collect();
    if let Some(shown) = &shown
        && redactions(shown, secrets).is_empty()
    {
        return Cow::Borrowed(text);
    }
    let mut visible = String::new();
    let mut at = vec![];
    let mut offset = 0;
    for (is_escape, seg) in ansi::segments(text.as_bytes()) {
        if !is_escape {
            let Ok(part) = std::str::from_utf8(seg) else {
                let scrubbed = crate::engine::task_record::scrub(&[text.to_owned()], secrets);
                return match scrubbed.into_iter().next() {
                    Some(s) if s != text => {
                        Cow::Owned(s.replace(bazel::bes::redact::REDACTED, marker))
                    }
                    _ => Cow::Borrowed(text),
                };
            };
            visible.push_str(part);
            at.extend(offset..offset + seg.len());
        }
        offset += seg.len();
    }
    let hidden = redactions(&visible, secrets);
    if hidden.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for range in hidden {
        let (start, end) = (at[range.start], at[range.end - 1] + 1);
        out.push_str(&text[from..start]);
        out.push_str(marker);
        for (is_escape, seg) in ansi::segments(&text.as_bytes()[start..end]) {
            if is_escape {
                out.push_str(std::str::from_utf8(seg).unwrap_or_default());
            }
        }
        from = end;
    }
    out.push_str(&text[from..]);
    Cow::Owned(out)
}

/// [`copy_only`] for Bazel's console as the console forwards it, whole
/// lines: kept apart from the task's own unended line.
pub fn copy_console_output(bytes: &[u8]) {
    if let Ok(mut copies) = OUTPUT.lock() {
        copies.copy(bytes, true, false);
    }
}

/// Write what the output files hold back of an unended line: the task that
/// [`keep_output`] returned `generation` for is over. A later task's files
/// are left alone.
pub fn flush_output(generation: u64) {
    let Ok(mut copies) = OUTPUT.lock() else {
        return;
    };
    if let Some(log) = copies
        .log
        .as_mut()
        .filter(|log| log.generation == generation)
    {
        log.flush();
    }
}

impl OutputLog {
    fn open(dir: &std::path::Path, secrets: Vec<String>) -> std::io::Result<OutputLog> {
        Ok(OutputLog {
            generation: GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            plain: LogFile::open(dir, OUTPUT_LOG)?,
            ansi: LogFile::open(dir, OUTPUT_ANSI)?,
            cap: MAX_OUTPUT_LOG,
            secrets: secrets
                .into_iter()
                .filter(|s| crate::engine::task_record::scrubs(s))
                .collect(),
            task: Stream::default(),
            console: Stream::default(),
            emitted: Style::default(),
            unlinked: Default::default(),
            unlinked_open: false,
        })
    }

    /// The task's own `bytes` as written: whole lines kept, an unended one
    /// held back.
    fn push(&mut self, bytes: &[u8]) {
        self.push_copy(bytes, false);
    }

    /// [`OutputLog::push`] as `unlinked` text ([`append_copy`]).
    fn push_unlinked(&mut self, bytes: &[u8]) {
        self.push_copy(bytes, true);
    }

    fn push_copy(&mut self, bytes: &[u8], unlinked: bool) {
        if !self.full() {
            append_copy(
                &mut self.task.pending,
                &mut self.task.unlinked_end,
                bytes,
                unlinked,
            );
            self.drain(false, false);
        }
    }

    /// What was copied before the files opened ([`Early::take`]), as it is.
    fn push_kept(&mut self, bytes: &[u8], unlinked_end: Option<usize>) {
        if !self.full() {
            let at = self.task.pending.len();
            self.task.pending.extend_from_slice(bytes);
            self.task.unlinked_end = unlinked_end.map(|end| at + end);
            self.drain(false, false);
        }
    }

    /// [`copy_console_output`]'s copy, apart from the task's own lines.
    fn push_console(&mut self, bytes: &[u8]) {
        if !self.full() {
            self.console.pending.extend_from_slice(bytes);
            self.drain(true, false);
        }
    }

    fn full(&self) -> bool {
        self.plain.full && self.ansi.full
    }

    /// What is held back of an unended line, kept.
    fn flush(&mut self) {
        self.drain(false, true);
        self.drain(true, true);
    }

    /// Write what the console's or the task's stream can give
    /// ([`Stream::take`]) to both files, as [`render`] has it.
    fn drain(&mut self, console: bool, all: bool) {
        let stream = if console {
            &mut self.console
        } else {
            &mut self.task
        };
        let Some(lines) = stream.take(&self.secrets, all) else {
            return;
        };
        let (plain, ansi, unlinked) =
            render(&lines, &mut stream.style, &mut self.emitted, &self.secrets);
        self.plain.write(&plain, self.cap);
        let at = self.ansi.written;
        self.ansi.write(&ansi, self.cap);
        let mut joins = self.unlinked_open;
        for span in &unlinked {
            let span = at + span.start as u64..(at + span.end as u64).min(self.ansi.written);
            if span.start >= span.end {
                continue;
            }
            match self.unlinked.back_mut() {
                Some(last)
                    if joins
                        && shows_nothing(
                            &ansi[(last.end.max(at) - at) as usize..(span.start - at) as usize],
                        ) =>
                {
                    last.end = span.end
                }
                _ => self.unlinked.push_back(span),
            }
            joins = true;
        }
        self.unlinked_open = match unlinked.last() {
            Some(last) => shows_nothing(&ansi[last.end..]),
            None => self.unlinked_open && shows_nothing(&ansi),
        };
        while self.unlinked.len() > MAX_UNLINKED_SPANS {
            self.unlinked.pop_front();
        }
    }

    /// The spans of `unlinked` text in `output.ansi` up to `end`, then
    /// those of `tail` (each at `tail_at` and after, where text read back
    /// puts it), for [`with_unlinked`].
    fn unlinked_spans(
        &self,
        end: u64,
        tail_at: u64,
        tail: &[std::ops::Range<usize>],
    ) -> Vec<std::ops::Range<u64>> {
        let mut spans: Vec<std::ops::Range<u64>> = self
            .unlinked
            .iter()
            .filter(|s| s.start < end)
            .map(|s| s.start..s.end.min(end))
            .collect();
        spans.extend(
            tail.iter()
                .map(|span| tail_at + span.start as u64..tail_at + span.end as u64),
        );
        spans
    }
}

/// `bytes` as [`OUTPUT_LOG`] and [`OUTPUT_ANSI`] keep them (see
/// [`keep_output`]): the same visible text, the second with its colour,
/// and where in the second the `unlinked` text is, each span within a
/// line. `style` is the writer's colour, carried from line to line, and
/// `emitted` the colour `output.ansi` was left in.
fn render(
    bytes: &[u8],
    style: &mut Style,
    emitted: &mut Style,
    secrets: &[String],
) -> (Vec<u8>, Vec<u8>, Vec<std::ops::Range<usize>>) {
    let text = String::from_utf8_lossy(bytes);
    let mut plain = Vec::with_capacity(bytes.len());
    let mut ansi = Vec::with_capacity(bytes.len());
    let mut unlinked = vec![];
    for line in text.split_inclusive('\n') {
        let (body, end) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        Line::of(body, style).write(&mut plain, &mut ansi, emitted, secrets, &mut unlinked);
        plain.extend_from_slice(end.as_bytes());
        ansi.extend_from_slice(end.as_bytes());
    }
    (plain, ansi, unlinked)
}

/// Add `span` of `ansi` to `spans`, sorted, joined to the last where what
/// is between them shows nothing ([`shows_nothing`]): one span for a run of
/// unlinked lines, whatever colours they change through.
fn add_span(spans: &mut Vec<std::ops::Range<usize>>, ansi: &[u8], span: std::ops::Range<usize>) {
    match spans.last_mut() {
        Some(last) if shows_nothing(&ansi[last.end..span.start]) => last.end = span.end,
        _ => spans.push(span),
    }
}

/// Whether `bytes` shows nothing: line ends and escapes alone.
fn shows_nothing(bytes: &[u8]) -> bool {
    bazel::console::ansi::segments(bytes)
        .all(|(escape, seg)| escape || seg.iter().all(|&b| b == b'\n'))
}

/// `text`, which starts at `start` in `output.ansi`, with `unlinked`'s
/// markers around each of `spans` (where in `output.ansi`, sorted) it
/// holds, closed and opened again at each line's end, so each line is
/// marked on its own for a reader that takes a line at a time.
fn with_unlinked(text: Vec<u8>, start: u64, spans: &[std::ops::Range<u64>]) -> Vec<u8> {
    use bazel::console::links::{UNLINKED_END, UNLINKED_START};
    let end = start + text.len() as u64;
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    for span in spans.iter().filter(|s| s.end > start && s.start < end) {
        let from = (span.start.max(start) - start) as usize;
        let to = (span.end.min(end) - start) as usize;
        out.extend_from_slice(&text[at..from]);
        out.extend_from_slice(UNLINKED_START);
        for (i, line) in text[from..to].split(|&b| b == b'\n').enumerate() {
            if i > 0 {
                out.extend_from_slice(UNLINKED_END);
                out.push(b'\n');
                out.extend_from_slice(UNLINKED_START);
            }
            out.extend_from_slice(line);
        }
        out.extend_from_slice(UNLINKED_END);
        at = to;
    }
    out.extend_from_slice(&text[at..]);
    out
}

/// Colour and text attributes as SGR sequences leave them: each attribute
/// set or cleared on its own (`22`, `39`, ...), so a writer that never
/// resets whole keeps a state of the same size.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Style {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    blink: bool,
    inverse: bool,
    hidden: bool,
    strike: bool,
    fg: Colour,
    bg: Colour,
    /// How deep in `unlinked` text: not colour, never written as a
    /// sequence, but where the files remember marked text
    /// ([`OutputLog::unlinked`]).
    unlinked: u16,
}

/// A foreground or background colour.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum Colour {
    #[default]
    Default,
    /// One of the 16, by its own code (`31`, `92`, `44`).
    Code(u8),
    /// One of the 256 (`38;5;n`).
    Index(u8),
    Rgb(u8, u8, u8),
}

impl Colour {
    /// The colour `38`/`48` (`base`) gives with `parts`: `5;n` or `2;r;g;b`,
    /// `;`- or `:`-separated (the latter with an optional colour space).
    fn extended(parts: &[&str]) -> Colour {
        let num = |s: &&str| s.parse::<u8>().ok();
        match parts.first().copied() {
            Some("5") => parts
                .get(1)
                .and_then(num)
                .map_or(Colour::Default, Colour::Index),
            Some("2") => {
                let rgb: Vec<u8> = parts[parts.len().saturating_sub(3).max(1)..]
                    .iter()
                    .filter_map(num)
                    .collect();
                match rgb[..] {
                    [r, g, b] => Colour::Rgb(r, g, b),
                    _ => Colour::Default,
                }
            }
            _ => Colour::Default,
        }
    }

    /// Its parameters, `base` (38 or 48) for an extended one.
    fn push_params(self, base: u8, out: &mut String) {
        use std::fmt::Write as _;
        if !out.is_empty() && self != Colour::Default {
            out.push(';');
        }
        let _ = match self {
            Colour::Default => Ok(()),
            Colour::Code(code) => write!(out, "{code}"),
            Colour::Index(n) => write!(out, "{base};5;{n}"),
            Colour::Rgb(r, g, b) => write!(out, "{base};2;{r};{g};{b}"),
        };
    }
}

impl Style {
    /// Apply the parameters of one SGR sequence, `ESC [ params m`.
    fn apply(&mut self, params: &str) {
        if params.is_empty() {
            self.reset();
            return;
        }
        let mut params = params.split(';').peekable();
        while let Some(p) = params.next() {
            // `38:5:208`: one parameter, its parts after colons.
            let mut parts = p.split(':');
            let code: u32 = match parts.next().unwrap_or("").parse() {
                Ok(code) => code,
                Err(_) if p.is_empty() => 0,
                Err(_) => continue,
            };
            match code {
                0 => self.reset(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 | 21 => self.underline = true,
                5 | 6 => self.blink = true,
                7 => self.inverse = true,
                8 => self.hidden = true,
                9 => self.strike = true,
                22 => (self.bold, self.dim) = (false, false),
                23 => self.italic = false,
                24 => self.underline = false,
                25 => self.blink = false,
                27 => self.inverse = false,
                28 => self.hidden = false,
                29 => self.strike = false,
                30..=37 | 90..=97 => self.fg = Colour::Code(code as u8),
                39 => self.fg = Colour::Default,
                40..=47 | 100..=107 => self.bg = Colour::Code(code as u8),
                49 => self.bg = Colour::Default,
                // The underline's colour (58) is consumed and dropped.
                38 | 48 | 58 => {
                    let mut more: Vec<&str> = parts.collect();
                    if more.is_empty() {
                        let count = match params.peek().copied() {
                            Some("5") => 2,
                            Some("2") => 4,
                            _ => 0,
                        };
                        more.extend(params.by_ref().take(count));
                    }
                    let colour = Colour::extended(&more);
                    match code {
                        38 => self.fg = colour,
                        48 => self.bg = colour,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    /// No colour or attribute, as an SGR reset leaves it, in `unlinked`
    /// text as deep as before.
    fn reset(&mut self) {
        *self = Style {
            unlinked: self.unlinked,
            ..Style::default()
        };
    }

    /// Its colour and attributes alone.
    fn colour(self) -> Style {
        Style {
            unlinked: 0,
            ..self
        }
    }

    /// Whether `seg`, an escape sequence, starts or ends `unlinked` text,
    /// taken into this style.
    fn unlink(&mut self, seg: &[u8]) -> bool {
        use bazel::console::links::{UNLINKED_END, UNLINKED_START};
        match seg {
            _ if seg == UNLINKED_START => self.unlinked = self.unlinked.saturating_add(1),
            _ if seg == UNLINKED_END => self.unlinked = self.unlinked.saturating_sub(1),
            _ => return false,
        }
        true
    }

    /// The parameters that set this style from none, `;`-separated.
    fn params(&self) -> String {
        let flags = [
            (self.bold, "1"),
            (self.dim, "2"),
            (self.italic, "3"),
            (self.underline, "4"),
            (self.blink, "5"),
            (self.inverse, "7"),
            (self.hidden, "8"),
            (self.strike, "9"),
        ];
        let mut params = String::new();
        for (_, p) in flags.iter().filter(|(on, _)| *on) {
            if !params.is_empty() {
                params.push(';');
            }
            params.push_str(p);
        }
        self.fg.push_params(38, &mut params);
        self.bg.push_params(48, &mut params);
        params
    }
}

/// Change `output.ansi`'s colour from `emitted` to `to`'s, as one sequence.
fn restyle(ansi: &mut Vec<u8>, emitted: &mut Style, to: &Style) {
    let to = &to.colour();
    if emitted == to {
        return;
    }
    let params = to.params();
    let sequence = match (*emitted == Style::default(), params.is_empty()) {
        (_, true) => "\x1b[0m".to_owned(),
        (true, false) => format!("\x1b[{params}m"),
        (false, false) => format!("\x1b[0;{params}m"),
    };
    ansi.extend_from_slice(sequence.as_bytes());
    *emitted = *to;
}

/// The furthest column a cursor movement reaches (`ESC [ 999 C`): a line's
/// own text goes as far as it is long.
const MAX_COLUMN: usize = 4096;

/// A line as it settled: its visible text, which colour each run of it is
/// in (where the run ends in `visible`, an index into `styles`), and the
/// colours, the last the one the line ends in.
struct Line {
    visible: String,
    runs: Vec<(usize, usize)>,
    styles: Vec<Style>,
}

/// Whether `c` is a control character the files drop (C0 but tab, DEL, C1).
fn dropped(c: char) -> bool {
    (c < ' ' && c != '\t') || ('\x7f'..='\u{9f}').contains(&c)
}

/// The parameters of `seg`, an escape sequence `ESC [ params final`, or ""
/// for another kind.
fn csi_params(seg: &[u8]) -> &str {
    match seg.strip_prefix(b"\x1b[") {
        Some(rest) => std::str::from_utf8(&rest[..rest.len().saturating_sub(1)]).unwrap_or(""),
        None => "",
    }
}

/// Apply `seg`, an SGR sequence, to `style`; a private one
/// (`ESC [ > 4 ; 2 m`) is not colour, and leaves it.
fn apply_sgr(style: &mut Style, seg: &[u8]) {
    let params = csi_params(seg);
    if !params.starts_with(['<', '=', '>', '?']) {
        style.apply(params);
    }
}

impl Line {
    fn of(line: &str, style: &mut Style) -> Line {
        let before = *style;
        Line::simple(line, style).unwrap_or_else(|| {
            *style = before;
            Cells::of(line, style).line()
        })
    }

    /// A line nothing in it moves back over (no carriage return, backspace,
    /// cursor movement, erase or combining mark), its text as written; else
    /// None, for [`Cells`].
    fn simple(line: &str, style: &mut Style) -> Option<Line> {
        use bazel::console::ansi;
        let mut out = Line {
            visible: String::with_capacity(line.len()),
            runs: vec![],
            styles: vec![*style],
        };
        for (is_escape, seg) in ansi::segments(line.as_bytes()) {
            if is_escape {
                let restyled = ansi::is_sgr(seg) && {
                    apply_sgr(style, seg);
                    true
                };
                if restyled || style.unlink(seg) {
                    if out.styles.last() != Some(style) {
                        out.end_run();
                        out.styles.push(*style);
                    }
                } else if seg.starts_with(b"\x1b[")
                    && matches!(seg.last(), Some(b'C' | b'D' | b'G' | b'K'))
                {
                    return None;
                }
                continue;
            }
            let text = std::str::from_utf8(seg).unwrap_or_default();
            if seg.is_ascii() && !seg.iter().any(|&b| b < b' ' || b == 0x7f) {
                out.visible.push_str(text);
                continue;
            }
            for c in text.chars() {
                match c {
                    '\r' | '\x08' => return None,
                    '\t' => out.visible.push(c),
                    c if dropped(c) => {}
                    c if !c.is_ascii() && ansi::char_width(c) == 0 => return None,
                    c => out.visible.push(c),
                }
            }
        }
        out.end_run();
        Some(out)
    }

    /// End the run of text in the current colour.
    fn end_run(&mut self) {
        let end = self.visible.len();
        if self.runs.last().is_none_or(|(at, _)| *at < end) {
            self.runs.push((end, self.styles.len() - 1));
        }
    }

    /// Write the line to `plain` and `ansi`, each secret as `<REDACTED>` in
    /// the colour of its first character, and where in `ansi` its
    /// `unlinked` text went to `unlinked`.
    fn write(
        &self,
        plain: &mut Vec<u8>,
        ansi: &mut Vec<u8>,
        emitted: &mut Style,
        secrets: &[String],
        unlinked: &mut Vec<std::ops::Range<usize>>,
    ) {
        let hidden = redactions(&self.visible, secrets);
        let mut hidden = hidden.iter().peekable();
        let text = |plain: &mut Vec<u8>, ansi: &mut Vec<u8>, s: &str| {
            plain.extend_from_slice(s.as_bytes());
            ansi.extend_from_slice(s.as_bytes());
        };
        let mut pos = 0;
        for &(end, style) in &self.runs {
            while pos < end {
                restyle(ansi, emitted, &self.styles[style]);
                let from = ansi.len();
                match hidden.next_if(|r| r.start < end) {
                    Some(range) => {
                        text(plain, ansi, &self.visible[pos..range.start]);
                        text(plain, ansi, bazel::bes::redact::REDACTED);
                        pos = range.end;
                    }
                    None => {
                        text(plain, ansi, &self.visible[pos..end]);
                        pos = end;
                    }
                }
                if self.styles[style].unlinked > 0 {
                    add_span(unlinked, ansi, from..ansi.len());
                }
            }
        }
        restyle(ansi, emitted, self.styles.last().unwrap());
    }
}

/// One column of a line that moves back over itself.
#[derive(Clone)]
enum Cell {
    /// A character, the combining marks that join it, how many columns it
    /// takes (a tab, to the next stop) and its colour, an index into
    /// [`Cells::styles`].
    Char(char, Option<Box<str>>, usize, usize),
    /// A further column of the character before it.
    Rest,
}

/// A line settled column by column, as a terminal shows it.
struct Cells {
    cells: Vec<Cell>,
    styles: Vec<Style>,
}

impl Cells {
    fn of(line: &str, style: &mut Style) -> Cells {
        use bazel::console::ansi;
        let mut out = Cells {
            cells: vec![],
            styles: vec![*style],
        };
        let mut col = 0usize;
        for (is_escape, seg) in ansi::segments(line.as_bytes()) {
            if is_escape {
                let restyled = ansi::is_sgr(seg) && {
                    apply_sgr(style, seg);
                    true
                };
                if restyled || style.unlink(seg) {
                    if out.styles.last() != Some(style) {
                        out.styles.push(*style);
                    }
                } else if seg.starts_with(b"\x1b[") {
                    let params = csi_params(seg);
                    // A count too large to parse is as far as it goes.
                    let n = match params.parse::<usize>() {
                        Ok(n) => n.max(1),
                        Err(_)
                            if !params.is_empty() && params.bytes().all(|b| b.is_ascii_digit()) =>
                        {
                            usize::MAX
                        }
                        Err(_) => 1,
                    };
                    let furthest = MAX_COLUMN.max(out.cells.len());
                    match (seg[seg.len() - 1], params) {
                        (b'K', "" | "0") => out.erase(col, usize::MAX),
                        (b'K', "1") => out.erase(0, col.saturating_add(1)),
                        (b'K', _) => out.erase(0, usize::MAX),
                        (b'C', _) => col = col.saturating_add(n).min(furthest),
                        (b'D', _) => col = col.saturating_sub(n),
                        (b'G', _) => col = (n - 1).min(furthest),
                        _ => {}
                    }
                }
                continue;
            }
            // An escape is ASCII, so the text between is whole characters.
            let text = std::str::from_utf8(seg).unwrap_or_default();
            for c in text.chars() {
                match c {
                    '\r' => col = 0,
                    '\x08' => col = col.saturating_sub(1),
                    c if dropped(c) => {}
                    c => col = out.put(col, c),
                }
            }
        }
        out
    }

    /// Erase the columns from `from` up to `to`: blanks within the line,
    /// nothing past its end.
    fn erase(&mut self, from: usize, to: usize) {
        if to >= self.cells.len() {
            self.cells.truncate(from);
            return;
        }
        if from >= to {
            return;
        }
        self.break_at(from);
        self.break_at(to - 1);
        for cell in &mut self.cells[from..to] {
            *cell = Cell::Char(' ', None, 1, 0);
        }
    }

    /// Blank columns up to `col`, where the line is shorter.
    fn pad(&mut self, col: usize) {
        let blank = Cell::Char(' ', None, 1, self.styles.len() - 1);
        if self.cells.len() < col {
            self.cells.resize(col, blank);
        }
    }

    /// Where a character that takes more than one column is written over
    /// in part, it is gone whole: blanks in its columns.
    fn break_at(&mut self, at: usize) {
        let Some(head) = self.cells[..(at + 1).min(self.cells.len())]
            .iter()
            .rposition(|cell| matches!(cell, Cell::Char(..)))
        else {
            return;
        };
        let Cell::Char(_, _, width, style) = self.cells[head] else {
            return;
        };
        if width > 1 && at < head + width {
            let end = (head + width).min(self.cells.len());
            for cell in &mut self.cells[head..end] {
                *cell = Cell::Char(' ', None, 1, style);
            }
        }
    }

    /// Write `c` at `col`, over what is there; where the next one goes.
    fn put(&mut self, col: usize, c: char) -> usize {
        let style = self.styles.len() - 1;
        let width = match c {
            '\t' => (col / 8 + 1) * 8 - col,
            c if c.is_ascii() => 1,
            c => bazel::console::ansi::char_width(c),
        };
        if c == '\t' && col < self.cells.len() {
            // Over text a tab only moves.
            return (col + width).min(MAX_COLUMN.max(self.cells.len()));
        }
        if width == 0 {
            // Joins the character before it.
            let end = col.min(self.cells.len());
            if let Some(Cell::Char(_, marks, _, _)) = self.cells[..end]
                .iter_mut()
                .rev()
                .find(|cell| matches!(cell, Cell::Char(..)))
            {
                let mut joined = marks.take().map(String::from).unwrap_or_default();
                joined.push(c);
                *marks = Some(joined.into_boxed_str());
                return col;
            }
            // With nothing before it, it joins a blank.
            let next = self.put(col, ' ');
            return self.put(next, c);
        }
        if col == self.cells.len() && width == 1 {
            self.cells.push(Cell::Char(c, None, 1, style));
            return col + 1;
        }
        self.pad(col + width);
        self.break_at(col);
        self.break_at(col + width - 1);
        self.cells[col] = Cell::Char(c, None, width, style);
        for rest in &mut self.cells[col + 1..col + width] {
            *rest = Cell::Rest;
        }
        col + width
    }

    /// As a [`Line`]: its text, in runs of one colour.
    fn line(self) -> Line {
        let mut out = Line {
            visible: String::with_capacity(self.cells.len()),
            runs: vec![],
            styles: self.styles,
        };
        let mut run_style = None;
        for cell in &self.cells {
            let Cell::Char(c, marks, _, style) = cell else {
                continue;
            };
            if run_style != Some(*style) {
                if let Some(previous) = run_style {
                    out.runs.push((out.visible.len(), previous));
                }
                run_style = Some(*style);
            }
            out.visible.push(*c);
            if let Some(marks) = marks {
                out.visible.push_str(marks);
            }
        }
        if let Some(previous) = run_style {
            out.runs.push((out.visible.len(), previous));
        }
        out
    }
}

/// Where in `text` a secret is, as sorted byte ranges that do not overlap,
/// a `<REDACTED>` already there skipped
/// ([`bazel::bes::redact::redaction_ranges`]).
fn redactions(text: &str, secrets: &[String]) -> Vec<std::ops::Range<usize>> {
    bazel::bes::redact::redaction_ranges(text.as_bytes(), secrets)
}

/// AXL `print()` that survives a closed stderr.
///
/// Starlark's default handler is a bare `eprintln!`, which panics when the
/// write fails — so any `print()` from AXL takes the process down as soon as a
/// reader leaves (`aspect build … | head`). The panic aborts mid-task, so the
/// task never runs its terminal update and its status-surface entry is
/// stranded showing "running".
///
/// Install with `eval.set_print_handler(&TOLERANT_PRINT_HANDLER)`. Discarding
/// the write matches `outln!`/`errln!`: nobody is reading the output, and
/// finishing the task matters more than the line nobody sees.
///
/// Where [`terminal_links`] holds, as Bazel's console is, a line's URLs and
/// paths to files that exist are written as links
/// ([`bazel::console::links`]), a relative path from where the process runs.
pub struct TolerantPrintHandler;

/// Whether the CLI's lines are written with links: its stderr reaches a
/// screen a person reads ([`crate::color::stderr_reaches_screen`]: a
/// terminal, or the TUI's), with a `TERM` other than `dumb` (which writes
/// an escape as text), not a CI job's (a file's link names the runner's
/// disk, and a log viewer may show the escape), and no coding agent reading
/// it (its environment set, as the Console feature's `auto` profile
/// checks), which gets each path once, plain.
pub(crate) fn terminal_links() -> bool {
    crate::color::stderr_reaches_screen()
        && std::env::var_os("TERM").is_some_and(|t| !t.is_empty() && t != "dumb")
        && !crate::ci::on_recognized_ci()
        && !crate::agent::detected(|v| std::env::var_os(v))
}

/// What a link to a file opens, as the Console feature's `file_hyperlink_format`
/// says once a task resolves it ([`set_link_format`]); until then
/// `ASPECT_FILE_HYPERLINK_FORMAT`, else the `config.json` files' `console.editor`
/// ([`config_link_format`]); and for `auto`, the editor
/// `LinkFormat::auto` finds (its terminal's, `$VISUAL`/`$EDITOR`'s, one
/// installed, on `PATH` or as a macOS app), else none.
static LINK_FORMAT: std::sync::RwLock<Option<bazel::console::links::LinkFormat>> =
    std::sync::RwLock::new(None);

/// The `file_hyperlink_format` and `write_link_urls` the Console feature's
/// args give this process's task, as written: `format_flag` and `urls_flag`
/// typed on the command line, and `format_config_axl` and `urls_config_axl`
/// assigned by a `config.axl` whether or not the flag beat it. Recorded as
/// the task's Console is resolved (`crate::engine::console`), for `aspect
/// settings show` (`crate::settings`).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LinkArgs {
    pub format_flag: Option<String>,
    pub format_config_axl: Option<String>,
    pub urls_flag: Option<String>,
    pub urls_config_axl: Option<String>,
}

static LINK_ARGS: std::sync::Mutex<LinkArgs> = std::sync::Mutex::new(LinkArgs {
    format_flag: None,
    format_config_axl: None,
    urls_flag: None,
    urls_config_axl: None,
});

/// Record the Console's link args ([`LinkArgs`]).
pub(crate) fn set_link_args(args: LinkArgs) {
    *LINK_ARGS.lock().unwrap_or_else(|e| e.into_inner()) = args;
}

/// The Console's `file_hyperlink_format` and `write_link_urls` args, as
/// last recorded ([`LinkArgs`]).
pub(crate) fn link_args() -> LinkArgs {
    LINK_ARGS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Make links to files in `format` from now on, for Bazel's console and the
/// CLI's own lines; `None` for `auto`.
pub(crate) fn set_link_format(format: Option<bazel::console::links::LinkFormat>) {
    if let Ok(mut slot) = LINK_FORMAT.write() {
        // `auto` is resolved now: an explicit `auto` is a choice made, not
        // one left to the environment.
        *slot = Some(format.unwrap_or_else(|| AUTO_LINK_FORMAT.clone()));
    }
}

/// What a link to a file opens now; see [`LINK_FORMAT`]. Before a task
/// resolves the Console, [`unconfigured_link_format`] of the `config.json`
/// files' `console.editor`.
pub(crate) fn link_format() -> bazel::console::links::LinkFormat {
    LINK_FORMAT
        .read()
        .ok()
        .and_then(|f| f.clone())
        .or_else(|| unconfigured_link_format(config_link_format()))
        .unwrap_or_else(|| AUTO_LINK_FORMAT.clone())
}

/// Make links to files in [`unconfigured_link_format`] of `config` from now
/// on, and write their URLs out as the environment and `config.json` say
/// ([`unconfigured_write_link_urls`]): for a task whose run has no Console
/// feature to resolve them.
pub(crate) fn set_unconfigured_links(config: Option<Option<bazel::console::links::LinkFormat>>) {
    set_link_format(unconfigured_link_format(config));
    set_write_link_urls(None);
}

/// What a link to a file opens with no Console arg to say:
/// `ASPECT_FILE_HYPERLINK_FORMAT` when it is a format or `auto`, else
/// `config` (the `config.json` files' `console.editor`, [`config_link_format`]);
/// `None` for `auto`.
pub(crate) fn unconfigured_link_format(
    config: Option<Option<bazel::console::links::LinkFormat>>,
) -> Option<bazel::console::links::LinkFormat> {
    match env_link_format() {
        Some(Ok(format)) => format,
        _ => config.flatten(),
    }
}

/// The `console.editor` of the `config.json` files ([`layered_editor`] of the
/// user's `~/.aspect/config.json` and the repository's
/// `.aspect/config.json`), read once for the process. Each invalid one is a
/// warning, once. Unit tests read none, so they never depend on the real
/// `HOME`.
pub(crate) fn config_link_format() -> Option<Option<bazel::console::links::LinkFormat>> {
    static CONFIG: std::sync::LazyLock<Option<Option<bazel::console::links::LinkFormat>>> =
        std::sync::LazyLock::new(|| {
            if cfg!(test) {
                return None;
            }
            let user = crate::config_json::user_path().ok();
            let repo = crate::config_json::repo_path();
            layered_editor(
                user.as_deref(),
                repo.as_deref(),
                crate::config_json::queue_warning,
            )
        });
    CONFIG.clone()
}

/// The `console.editor` of the `config.json` at `user`, else of the one at `repo`, a
/// team's default: `None` when neither sets one, else a format or `None` for
/// `auto`. The repository's takes an editor's name, `auto` or `none` only,
/// never a URL template, so a cloned repository's data cannot make a click
/// open any scheme it likes. An invalid one (for anyone, a `file://` format)
/// goes to `warn` and reads as unset, so the next decides.
pub(crate) fn layered_editor(
    user: Option<&std::path::Path>,
    repo: Option<&std::path::Path>,
    mut warn: impl FnMut(crate::config_json::Warning),
) -> Option<Option<bazel::console::links::LinkFormat>> {
    [(user, false), (repo, true)]
        .into_iter()
        .filter_map(|(path, named_only)| Some((path?, named_only)))
        .find_map(|(path, named_only)| {
            editor_link_format(path, named_only).unwrap_or_else(|warning| {
                warn(warning);
                None
            })
        })
}

/// The `console.editor` setting in the `config.json` at `path`: `None` when
/// the file or the key is missing, else a format or `None` for `auto`, or a
/// warning naming the file when the file is unreadable or not a JSON object
/// (worded as every reader of the file words it, see
/// `crate::config_json::snapshot`) or the value is not one [`parse_link_format`]
/// takes.
pub(crate) fn editor_link_format(
    path: &std::path::Path,
    named_only: bool,
) -> Result<Option<Option<bazel::console::links::LinkFormat>>, crate::config_json::Warning> {
    let warning = |breaks_at: Option<crate::config_json::ShapeBreak>, e: String| {
        crate::config_json::Warning {
            path: path.to_path_buf(),
            breaks_at,
            text: format!("{e}; ignoring it"),
        }
    };
    let value = crate::config_json::editor(path).map_err(|e| {
        warning(
            Some(crate::config_json::file_shape_break(path, "console.editor")),
            e,
        )
    })?;
    let Some(value) = value else {
        return Ok(None);
    };
    parse_link_format(&value, named_only)
        .map(Some)
        .map_err(|e| {
            // The hint last, after what is done about it.
            let near = crate::suggest::closest(&value, link_format_names())
                .map(|n| format!(". Did you mean {n:?}?"))
                .unwrap_or_default();
            crate::config_json::Warning {
                path: path.to_path_buf(),
                breaks_at: None,
                text: format!(
                    "{} {}: {e}; ignoring it{near}",
                    crate::config_json::tilde(path),
                    crate::config_json::spelled("console.editor")
                ),
            }
        })
}

/// The names a link format takes, for a "did you mean": `auto`, `none` and
/// the editors'.
pub(crate) fn link_format_names() -> impl Iterator<Item = &'static str> {
    ["auto", "none"].into_iter().chain(
        bazel::console::links::LinkFormat::ALIASES
            .iter()
            .map(|(name, _, _)| *name),
    )
}

/// A `console.editor` value, or `ASPECT_FILE_HYPERLINK_FORMAT`'s or the
/// Console's `file_hyperlink_format` (one wording for a bad one wherever it
/// is given): `auto` (`None`), else a format (`file` and every `file://`
/// one are not). With `named_only`, for a repository's
/// `config.json`, an editor's name, `auto` or `none` only, never a URL
/// template, so a cloned repository's data cannot make a click open any
/// scheme it likes.
pub(crate) fn parse_link_format(
    value: &str,
    named_only: bool,
) -> Result<Option<bazel::console::links::LinkFormat>, String> {
    use bazel::console::links::LinkFormat;
    if value == "auto" {
        return Ok(None);
    }
    let editors = LinkFormat::ALIASES
        .iter()
        .map(|(name, _, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    let named = format!("auto, none or an editor's name ({editors})");
    let file = value == "file" || value == "kitty" || value.trim_start().starts_with("file:");
    let format = LinkFormat::parse(value).map_err(|_| {
        if file {
            format!(
                "{value:?} is not {named}: a file:// link has the system open the file, which \
                 may run it"
            )
        } else if named_only {
            format!("{value:?} is not {named}")
        } else {
            format!(
                "{value:?} is not auto, none, an editor's name ({editors}) or a URL template \
                 naming {{path}}"
            )
        }
    })?;
    if named_only && !repository_may_choose(value, &format) {
        return Err(format!(
            "{value:?} is not {named}; a URL template belongs in your own ~/.aspect/config.json"
        ));
    }
    Ok(Some(format))
}

/// Whether a repository's `config.json` may choose `value` (parsed as
/// `format`): `none` or an editor's name, never a URL template, which may
/// name any scheme.
fn repository_may_choose(value: &str, format: &bazel::console::links::LinkFormat) -> bool {
    use bazel::console::links::LinkFormat;
    match format {
        LinkFormat::None => true,
        LinkFormat::Template(_) => LinkFormat::ALIASES
            .iter()
            .any(|(name, _, _)| *name == value),
    }
}

/// Whether links' URLs are written beside them too: Terminal.app, which
/// shows no OSC 8 link but opens a URL written out by Cmd+double-click,
/// unless `console.write_link_urls` is `never` ([`write_link_urls`]); never in the
/// TUI's bridged child, whose links the TUI marks and opens itself.
pub(crate) fn links_as_text() -> bool {
    std::env::var_os("TERM_PROGRAM").is_some_and(|t| t == "Apple_Terminal")
        && crate::engine::bridge::accepted().is_none()
        && write_link_urls() == WriteLinkUrls::Auto
}

/// The `console.write_link_urls` setting: whether a link's URL is written beside it
/// where the terminal shows no link (Terminal.app). `Auto` writes it there,
/// `Never` nowhere; a link itself, and what it opens, are left as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteLinkUrls {
    Auto,
    Never,
}

impl WriteLinkUrls {
    /// Every value, as typed.
    pub(crate) const VALUES: [&'static str; 2] = ["auto", "never"];

    /// `value` as typed, else why not, naming the valid values.
    pub(crate) fn parse(value: &str) -> Result<WriteLinkUrls, String> {
        match value {
            "auto" => Ok(WriteLinkUrls::Auto),
            "never" => Ok(WriteLinkUrls::Never),
            other => Err(format!("{other:?} is neither auto nor never")),
        }
    }
}

/// `write_link_urls` as the Console feature resolves it for this process's
/// task ([`set_write_link_urls`]); `None` until then, or for a task with no
/// Console, when [`unconfigured_write_link_urls`] of the environment and
/// the `config.json` files decides.
static WRITE_LINK_URLS: std::sync::RwLock<Option<WriteLinkUrls>> = std::sync::RwLock::new(None);

/// Write links' URLs out as `value` says from now on, for Bazel's console,
/// the CLI's own lines and a screen's dump; `None` for what the environment
/// and `config.json` say ([`unconfigured_write_link_urls`]).
pub(crate) fn set_write_link_urls(value: Option<WriteLinkUrls>) {
    if let Ok(mut slot) = WRITE_LINK_URLS.write() {
        *slot = value;
    }
}

/// Whether links' URLs are written out now; see [`WRITE_LINK_URLS`].
pub(crate) fn write_link_urls() -> WriteLinkUrls {
    WRITE_LINK_URLS
        .read()
        .ok()
        .and_then(|v| *v)
        .or_else(|| unconfigured_write_link_urls(env_write_link_urls(), config_write_link_urls()))
        .unwrap_or(WriteLinkUrls::Auto)
}

/// `write_link_urls` with no Console arg to say: `env`
/// (`ASPECT_WRITE_LINK_URLS`, [`env_write_link_urls`]) when it is valid,
/// else `config` (the `config.json` files', [`config_write_link_urls`]);
/// `None` when neither sets it.
pub(crate) fn unconfigured_write_link_urls(
    env: Option<Result<WriteLinkUrls, String>>,
    config: Option<WriteLinkUrls>,
) -> Option<WriteLinkUrls> {
    match env {
        Some(Ok(value)) => Some(value),
        _ => config,
    }
}

/// `ASPECT_WRITE_LINK_URLS`, when set and not empty: its value, or why it
/// is none.
pub(crate) fn env_write_link_urls() -> Option<Result<WriteLinkUrls, String>> {
    let value = std::env::var("ASPECT_WRITE_LINK_URLS")
        .ok()
        .filter(|v| !v.is_empty())?;
    Some(WriteLinkUrls::parse(&value).map_err(|e| format!("ASPECT_WRITE_LINK_URLS: {e}")))
}

/// The `console.write_link_urls` of the user's `~/.aspect/config.json`,
/// else of the repository's `.aspect/config.json`, read once for the
/// process; `None` when neither sets it. Each invalid one is a warning
/// (`crate::config_json::queue_warning`) and reads as unset, so the next
/// decides. Unit tests read none, so they never depend on the real `HOME`.
pub(crate) fn config_write_link_urls() -> Option<WriteLinkUrls> {
    static CONFIG: std::sync::LazyLock<Option<WriteLinkUrls>> = std::sync::LazyLock::new(|| {
        if cfg!(test) {
            return None;
        }
        let user = crate::config_json::user_path().ok();
        let repo = crate::config_json::repo_path();
        [user, repo].into_iter().flatten().find_map(|path| {
            json_write_link_urls(&path).unwrap_or_else(|warning| {
                crate::config_json::queue_warning(warning);
                None
            })
        })
    });
    *CONFIG
}

/// The `console.write_link_urls` setting in the `config.json` at `path`:
/// `None` when the file or the key is missing, else its value, or a warning
/// naming the file when the file is unreadable or not a JSON object
/// (worded as every reader of the file words it, see
/// `crate::config_json::snapshot`), a step on the way is not an object, or
/// the value is not one [`WriteLinkUrls::parse`] takes.
fn json_write_link_urls(
    path: &std::path::Path,
) -> Result<Option<WriteLinkUrls>, crate::config_json::Warning> {
    const KEY: &str = "console.write_link_urls";
    let warning = |breaks_at: Option<crate::config_json::ShapeBreak>, e: String| {
        crate::config_json::Warning {
            path: path.to_path_buf(),
            breaks_at,
            text: format!("{e}; ignoring it"),
        }
    };
    let shape = |e: String| warning(Some(crate::config_json::file_shape_break(path, KEY)), e);
    let Some(object) = crate::config_json::snapshot(path).map_err(shape)? else {
        return Ok(None);
    };
    let Some(value) = crate::config_json::setting(&object, KEY)
        .map_err(|e| shape(format!("{} {e}", crate::config_json::tilde(path))))?
    else {
        return Ok(None);
    };
    let spelled = format!(
        "{} {}",
        crate::config_json::tilde(path),
        crate::config_json::spelled(KEY)
    );
    let Some(text) = value.as_str() else {
        return Err(shape(format!("{spelled} is {value}, not a string")));
    };
    WriteLinkUrls::parse(text).map(Some).map_err(|e| {
        // The hint last, after what is done about it, as `console.editor`'s.
        let near = crate::suggest::closest(text, WriteLinkUrls::VALUES)
            .map(|n| format!(". Did you mean {n:?}?"))
            .unwrap_or_default();
        let mut warning = warning(None, format!("{spelled}: {e}"));
        warning.text.push_str(&near);
        warning
    })
}

/// `auto`'s format for this process: its environment, and the editors
/// installed (on its `PATH`, or as macOS apps), looked up once.
static AUTO_LINK_FORMAT: std::sync::LazyLock<bazel::console::links::LinkFormat> =
    std::sync::LazyLock::new(|| {
        bazel::console::links::LinkFormat::auto(
            |v| std::env::var_os(v),
            bazel::console::links::installed,
        )
    });

/// `ASPECT_FILE_HYPERLINK_FORMAT`, when set and not empty: a format, `None` for
/// `auto`, or why it is neither.
pub(crate) fn env_link_format() -> Option<Result<Option<bazel::console::links::LinkFormat>, String>>
{
    let value = std::env::var("ASPECT_FILE_HYPERLINK_FORMAT")
        .ok()
        .filter(|v| !v.is_empty())?;
    Some(parse_link_format(&value, false).map_err(|e| {
        format!(
            "ASPECT_FILE_HYPERLINK_FORMAT: {e}{}",
            crate::suggest::did_you_mean(&value, link_format_names())
        )
    }))
}

/// Links what the CLI's own lines name, when [`terminal_links`] holds; each
/// use sets its format and whether it writes URLs out ([`set_print_links`]).
static PRINT_LINKER: std::sync::LazyLock<Option<std::sync::Mutex<bazel::console::links::Linker>>> =
    std::sync::LazyLock::new(|| {
        if !terminal_links() {
            return None;
        }
        let base = std::env::current_dir().ok()?;
        Some(std::sync::Mutex::new(
            bazel::console::links::Linker::new(vec![base]).with_files(
                bazel::console::links::FileLinks::none().counted(PRINT_WRITTEN.clone()),
            ),
        ))
    });

/// `linker` (the [`PRINT_LINKER`]) linking as the run says now: in
/// [`link_format`], styled as [`print_link_style`], with URLs written out
/// where [`links_as_text`] holds.
fn set_print_links(linker: &mut bazel::console::links::Linker) {
    linker.set_format(link_format());
    linker.set_style(print_link_style());
    linker.set_written(links_as_text());
}

/// The URLs [`PRINT_LINKER`] has written out beside its links (the macOS
/// Terminal's), for a count of what one pass of it wrote ([`links_written`]).
static PRINT_WRITTEN: std::sync::LazyLock<bazel::console::links::WrittenCount> =
    std::sync::LazyLock::new(Default::default);

/// How many URLs the CLI's own linker has written out beside its links so
/// far: before and after a pass, what that pass wrote.
pub(crate) fn links_written() -> u64 {
    PRINT_WRITTEN.get()
}

/// How the CLI's own lines style their links: the process's theme as it is
/// now, which a run's configs and the terminal's background may have changed.
fn print_link_style() -> Option<bazel::console::links::LinkStyle> {
    crate::color::console_supports_color()
        .then(|| bazel::console::links::LinkStyle::of(&crate::theme::of_process()))
}

/// `line` with its URLs and paths linked as AXL `print()`'s are, for a line
/// the runtime writes itself (the banner); off a person's terminal, as it is
/// but for `ansi.unlinked`'s markers ([`bazel::console::links::strip_unlinked`]).
pub(crate) fn linked(line: &str) -> String {
    match PRINT_LINKER.as_ref().and_then(|l| l.lock().ok()) {
        Some(mut linker) => {
            set_print_links(&mut linker);
            String::from_utf8(linker.link_written(line.as_bytes()))
                .unwrap_or_else(|_| line.to_string())
        }
        None => String::from_utf8_lossy(&bazel::console::links::strip_unlinked(line.as_bytes()))
            .into_owned(),
    }
}

impl starlark::PrintHandler for TolerantPrintHandler {
    /// `text` on stderr, linked where [`terminal_links`] holds; its copy
    /// keeps `unlinked`'s markers, for a dump that links it again.
    fn println(&self, text: &str) -> starlark::Result<()> {
        let mut marked = match PRINT_LINKER.as_ref().and_then(|l| l.lock().ok()) {
            Some(mut linker) => {
                set_print_links(&mut linker);
                linker.link_written_marked(text.as_bytes())
            }
            None => text.as_bytes().to_vec(),
        };
        // Written with the linker let go: a dump holds the target and links
        // its lines through it.
        marked.push(b'\n');
        let _ = write_std(2, &marked);
        Ok(())
    }
}

/// Shared instance: the handler holds no state of its own, only the
/// process-wide [`PRINT_LINKER`].
pub static TOLERANT_PRINT_HANDLER: TolerantPrintHandler = TolerantPrintHandler;

/// Source scan behind the `no_panicking_print_macros` tests.
///
/// Returns `path:line: text` for every `println!` / `eprintln!` / `print!` /
/// `eprint!` outside a test module. Each crate embeds its own sources and
/// asserts the result is empty, so a reintroduced macro fails at the source
/// rather than as a task stranded mid-run months later.
///
/// `#[doc(hidden)]`: it exists for those tests, not as API.
#[doc(hidden)]
pub fn panicking_print_macros(sources: &include_dir::Dir<'_>) -> Vec<String> {
    /// The macros that panic on a failed write. Matched with the trailing `(`
    /// so `outln!(` and `errln!(` do not collide with `println!(`/`eprintln!(`.
    const BANNED: [&str; 4] = ["println!(", "eprintln!(", "print!(", "eprint!("];

    let mut found = Vec::new();
    let mut dirs = vec![sources];
    while let Some(dir) = dirs.pop() {
        for entry in dir.entries() {
            match entry {
                include_dir::DirEntry::Dir(d) => dirs.push(d),
                include_dir::DirEntry::File(f) => {
                    let path = f.path().to_string_lossy().to_string();
                    // `out.rs` defines the replacements in terms of the real writers.
                    if !path.ends_with(".rs") || path.ends_with("out.rs") {
                        continue;
                    }
                    let Some(text) = f.contents_utf8() else {
                        continue;
                    };
                    for (n, line) in text.lines().enumerate() {
                        let trimmed = line.trim_start();
                        // A panic in a test is just a test failure.
                        if trimmed.starts_with("#[cfg(test)]") {
                            break;
                        }
                        if trimmed.starts_with("//") {
                            continue;
                        }
                        if BANNED.iter().any(|m| line.contains(m)) {
                            found.push(format!("{path}:{}: {trimmed}", n + 1));
                        }
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use bazel::console::links::LinkFormat;

    /// One wording wherever a link format is given; a `config.json`'s
    /// warning names the closest last, after what is done about it.
    #[test]
    fn a_link_format_names_the_closest() {
        let err = super::parse_link_format("vscod", false).unwrap_err();
        assert!(
            err.starts_with("\"vscod\" is not auto, none, an editor's name (vscode")
                && err.ends_with("naming {path}"),
            "{err}"
        );
        assert_eq!(super::parse_link_format("auto", false), Ok(None));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"settings": {"console": {"editor": "zedd"}}}"#).unwrap();
        let warning = super::editor_link_format(&path, true).unwrap_err();
        assert!(
            warning
                .text
                .ends_with("; ignoring it. Did you mean \"zed\"?"),
            "{}",
            warning.text
        );
        assert_eq!(warning.breaks_at, None, "a value, not a shape");
    }

    /// A `config.json`'s invalid `console.write_link_urls` names the closest
    /// value last, after what is done about it, as `console.editor`'s does.
    #[test]
    fn a_config_json_write_link_urls_names_the_closest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"settings": {"console": {"write_link_urls": "nevr"}}}"#,
        )
        .unwrap();
        let warning = super::json_write_link_urls(&path).unwrap_err();
        assert!(
            warning.text.ends_with(
                "\"settings\".\"console\".\"write_link_urls\": \"nevr\" is neither auto nor \
                 never; ignoring it. Did you mean \"never\"?"
            ),
            "{}",
            warning.text
        );
        assert_eq!(warning.breaks_at, None, "a value, not a shape");
    }

    /// With no Console arg, `write_link_urls` is the environment's when it
    /// is valid, else the `config.json` files'; an invalid environment value
    /// falls through to them, and neither leaves it unset.
    #[test]
    fn unconfigured_write_link_urls_takes_the_env_then_config_json() {
        use super::WriteLinkUrls::{Auto, Never};
        use super::unconfigured_write_link_urls as unconfigured;
        assert_eq!(unconfigured(Some(Ok(Never)), Some(Auto)), Some(Never));
        assert_eq!(unconfigured(None, Some(Never)), Some(Never));
        assert_eq!(
            unconfigured(Some(Err("ASPECT_WRITE_LINK_URLS: bad".into())), Some(Never)),
            Some(Never),
            "an invalid env value falls through to config.json"
        );
        assert_eq!(unconfigured(Some(Err("bad".into())), None), None);
        assert_eq!(unconfigured(None, None), None);
    }

    /// `parts` written to a task's files one after the other: what
    /// `output.log` and a dump from the start have. Guards whole-line
    /// rendering: a line written in parts reads as the same bytes written
    /// at once (a mark changes nothing in the files, which the pty tests
    /// with a screen check end to end).
    fn written_in_parts(parts: &[(&[u8], bool)], secrets: &[&str]) -> (String, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let mut log =
            super::OutputLog::open(dir.path(), secrets.iter().map(|s| s.to_string()).collect())
                .unwrap();
        for (part, console) in parts {
            if *console {
                log.push_console(part);
            } else {
                log.push(part);
            }
        }
        let dump = log.ansi_since(0).unwrap();
        log.flush();
        let text = std::fs::read_to_string(dir.path().join(super::OUTPUT_LOG)).unwrap();
        (text, dump)
    }

    #[test]
    fn a_secret_cut_by_a_mark_is_redacted_in_the_files() {
        let (text, _) = written_in_parts(
            &[(b"token=SECR", false), (b"ET123\n", false)],
            &["SECRET123"],
        );
        assert!(!text.contains("SECRET123"), "redacted: {text:?}");
        let (whole, _) = written_in_parts(&[(b"token=SECRET123\n", false)], &["SECRET123"]);
        assert_eq!(text, whole);
    }

    #[test]
    fn an_overwrite_across_a_mark_is_one_line() {
        let (text, _) = written_in_parts(&[(b"10%", false), (b"\r20%\n", false)], &[]);
        let (whole, _) = written_in_parts(&[(b"10%\r20%\n", false)], &[]);
        assert_eq!(text, whole);
        assert!(!text.contains("10%20%"), "{text:?}");
        let (erased, _) = written_in_parts(
            &[(b"Downloading 1/3", false), (b"\x1b[2K\rDone\n", false)],
            &[],
        );
        assert!(!erased.contains("Downloading 1/3Done"), "{erased:?}");
    }

    /// `text` as `ansi.unlinked` marks it.
    fn unlinked(text: &str) -> String {
        use bazel::console::links::{UNLINKED_END, UNLINKED_START};
        let mut v = UNLINKED_START.to_vec();
        v.extend_from_slice(text.as_bytes());
        v.extend_from_slice(UNLINKED_END);
        String::from_utf8(v).unwrap()
    }

    /// `unlinked` text is never in the files, but read back it is marked
    /// again, line by line and nested or not, across a write cut mid-line,
    /// a colour change and a carriage return, and in the unended line too.
    #[test]
    fn unlinked_text_is_marked_again_when_read_back_and_never_kept() {
        let inner = unlinked("b.cc");
        let parts = format!(
            "x {} y\n{}\n\x1b[31m{}\x1b[0m\nold\r{}",
            unlinked("a.cc"),
            unlinked(&format!("{inner} c.cc\nd.cc")),
            unlinked("red.cc"),
            unlinked("tail"),
        );
        let (text, dump) = written_in_parts(
            &[
                (&parts.as_bytes()[..10], false),
                (&parts.as_bytes()[10..], false),
            ],
            &[],
        );
        assert!(!text.contains("aspect:"), "never in output.log: {text:?}");
        let dump = String::from_utf8(dump).unwrap();
        let lines: Vec<&str> = dump.split('\n').collect();
        assert_eq!(lines[0], format!("x {} y", unlinked("a.cc")));
        assert_eq!(lines[1], unlinked("b.cc c.cc"), "nested, then on: {dump:?}");
        assert_eq!(lines[2], unlinked("d.cc"), "each line marked: {dump:?}");
        assert_eq!(lines[3], unlinked("\x1b[31mred.cc") + "\x1b[0m");
        assert_eq!(lines[4], unlinked("tail"), "the unended line: {dump:?}");
        let dir = tempfile::tempdir().unwrap();
        let mut log = super::OutputLog::open(dir.path(), vec![]).unwrap();
        log.push(parts.as_bytes());
        log.flush();
        let ansi = std::fs::read_to_string(dir.path().join(super::OUTPUT_ANSI)).unwrap();
        assert!(!ansi.contains("aspect:"), "never in output.ansi: {ansi:?}");
    }

    /// An `unlinked` copy of each write, as stdout's are: what it reads
    /// back and what `output.log` keeps.
    fn copied_unlinked(writes: &[&[u8]], secrets: &[&str]) -> (OutputLogFiles, String) {
        let dir = tempfile::tempdir().unwrap();
        let mut log =
            super::OutputLog::open(dir.path(), secrets.iter().map(|s| s.to_string()).collect())
                .unwrap();
        for write in writes {
            log.push_unlinked(write);
        }
        let dump = String::from_utf8(log.ansi_since(0).unwrap()).unwrap();
        log.flush();
        (
            OutputLogFiles {
                dir,
                spans: log.unlinked.len(),
            },
            dump,
        )
    }

    /// The files [`copied_unlinked`] wrote, and how many spans it kept.
    struct OutputLogFiles {
        dir: tempfile::TempDir,
        spans: usize,
    }

    impl OutputLogFiles {
        fn read(&self, name: &str) -> String {
            String::from_utf8(std::fs::read(self.dir.path().join(name)).unwrap()).unwrap()
        }
    }

    /// Writes that split a character and a colour between them read back
    /// whole, in one span: no marker lands inside either.
    #[test]
    fn unlinked_writes_split_inside_a_character_or_an_escape_read_back_whole() {
        let (files, dump) = copied_unlinked(
            &[b"caf\xc3", b"\xa9 \x1b[3", b"1mred\x1b[0m src/a.cc\n"],
            &[],
        );
        assert_eq!(files.read(super::OUTPUT_LOG), "caf\u{e9} red src/a.cc\n");
        assert_eq!(
            files.read(super::OUTPUT_ANSI),
            "caf\u{e9} \x1b[31mred\x1b[0m src/a.cc\n"
        );
        assert_eq!(files.spans, 1);
        assert_eq!(
            dump,
            unlinked("caf\u{e9} \x1b[31mred\x1b[0m src/a.cc") + "\n"
        );
    }

    /// Many coloured unlinked lines are one span, so the cap counts runs of
    /// lines, not colours, and every line reads back marked.
    #[test]
    fn coloured_unlinked_lines_are_one_span() {
        let lines: Vec<String> = (0..20000)
            .map(|i| format!("\x1b[3{}mline {i}\x1b[0m src/a.cc\n", i % 7))
            .collect();
        let writes: Vec<&[u8]> = lines.iter().map(|l| l.as_bytes()).collect();
        let (files, dump) = copied_unlinked(&writes, &[]);
        assert_eq!(files.spans, 1);
        let read: Vec<&str> = dump.lines().collect();
        assert_eq!(read.len(), 20000);
        let marked = |l: &&str| {
            matches!((l.find("\x1b_aspect:unlinked"), l.find("line")), (Some(a), Some(b)) if a < b)
                && l.ends_with("src/a.cc\x1b_aspect:/unlinked\x1b\\")
        };
        assert!(
            read.iter().all(marked),
            "{:?}",
            read.iter().find(|l| !marked(l))
        );
    }

    /// A secret an unlinked write ends partway through, on an unended line
    /// past [`MAX_PENDING`], is held back whole: its end marker does not
    /// count as the bytes kept.
    #[test]
    fn a_secret_split_by_unlinked_writes_past_the_pending_limit_is_redacted() {
        let long = "x".repeat(super::MAX_PENDING + 10);
        let (files, _) = copied_unlinked(
            &[format!("{long} SECR").as_bytes(), b"ET123\n"],
            &["SECRET123"],
        );
        let kept = files.read(super::OUTPUT_LOG);
        assert!(
            !kept.contains("SECR"),
            "redacted: {:?}",
            &kept[kept.len() - 40..]
        );
        assert!(
            kept.ends_with("<REDACTED>\n"),
            "{:?}",
            &kept[kept.len() - 40..]
        );
    }

    /// A print whose `unlinked` text never ends leaves the next one linked,
    /// as the linker leaves its next record.
    #[test]
    fn an_unended_unlinked_span_ends_with_its_copy() {
        let (_, dump) = written_in_parts(
            &[
                (b"a \x1b_aspect:unlinked\x1b\\b.cc\n", false),
                (b"c.cc\n", false),
            ],
            &[],
        );
        assert_eq!(dump, format!("a {}\nc.cc\n", unlinked("b.cc")).into_bytes());
    }

    /// What `Early` keeps past its limit starts its cut span again, so the
    /// lines after the cut still read back marked.
    #[test]
    fn early_output_cut_inside_a_span_is_marked_again() {
        let mut early = super::Early {
            bytes: vec![],
            unlinked_end: None,
        };
        let line = "o".repeat(99) + "\n";
        early.push(line.repeat(2 * super::MAX_EARLY / 100).as_bytes(), true);
        let (bytes, _) = early.take();
        let dir = tempfile::tempdir().unwrap();
        let mut log = super::OutputLog::open(dir.path(), vec![]).unwrap();
        log.push(&bytes);
        let dump = String::from_utf8(log.ansi_since(0).unwrap()).unwrap();
        assert!(dump.lines().count() > 100, "{}", dump.len());
        assert!(
            dump.lines().all(|l| l == unlinked(&"o".repeat(99))),
            "{:?}",
            dump.lines().find(|l| *l != unlinked(&"o".repeat(99)))
        );
    }

    /// [`super::safe_cut`] as a scan of all of `b` from its start: what the
    /// tail scan must agree with.
    fn safe_cut_from_start(b: &[u8], at: usize) -> usize {
        let mut at = at.min(b.len());
        let mut i = 0;
        for (is_escape, seg) in bazel::console::ansi::segments(b) {
            let end = i + seg.len();
            if end > at || (end == at && is_escape && !super::escape_ended(seg)) {
                if is_escape {
                    at = i;
                }
                break;
            }
            i = end;
        }
        super::safe_cut_from(b, at, at)
    }

    /// The tail scan cuts where a scan from the start does, at every byte
    /// of lines with each kind of escape, a string's terminator, a lone
    /// ESC, `unlinked`'s markers and a character cut short; and an nF
    /// escape (`ESC ( B`) is held back until its final byte.
    #[test]
    fn a_cut_from_the_tail_is_a_cut_from_the_start() {
        let lines: [&[u8]; 5] = [
            b"a\x1b[31mred\x1b[0m \x1b(Bx\x1b(",
            b"see \x1b]8;;file:///a\x1b\\a\x1b]8;;\x1b\\ \x1b]0;t\x07end\x1b",
            b"\x1b_aspect:unlinked\x1b\\caf\xc3\xa9\x1b_aspect:/unlinked\x1b\\ \xe6\x97",
            b"\x1b\\ ESC-backslash \x1bP1;2q data\x1b\\ \x1b",
            b"\x1b\x1b[1mb\x1b[",
        ];
        for line in lines {
            for at in 0..=line.len() {
                assert_eq!(
                    super::safe_cut(line, at),
                    safe_cut_from_start(line, at),
                    "{:?} at {at}",
                    String::from_utf8_lossy(line)
                );
            }
        }
        assert_eq!(super::safe_cut(b"ab\x1b(", 4), 2, "an nF escape held back");
        assert_eq!(super::safe_cut(b"ab\x1b(B", 5), 5);
    }

    /// `Early` cut where no line ends after the cut starts past the escape
    /// the cut would split, not inside it.
    #[test]
    fn early_output_cut_without_a_line_end_splits_no_escape() {
        let mut early = super::Early {
            bytes: vec![],
            unlinked_end: None,
        };
        // The cut lands inside an escape: 6 * 65536 + 1 - 65536 is 3 past
        // a repetition's start.
        let mut bytes = b"\x1b[31mx".repeat(super::MAX_EARLY);
        bytes.push(b'z');
        early.push(&bytes, false);
        let (bytes, _) = early.take();
        assert!(bytes.len() <= super::MAX_EARLY + 8, "{}", bytes.len());
        assert!(
            bytes.starts_with(b"\x1b[31m") || bytes.starts_with(b"x\x1b[31m"),
            "{:?}",
            String::from_utf8_lossy(&bytes[..16])
        );
    }

    #[test]
    fn a_character_split_by_a_mark_is_whole() {
        let (text, _) = written_in_parts(&[(b"caf\xc3", false), (b"\xa9\n", false)], &[]);
        assert!(text.contains("café"), "{text:?}");
    }

    #[test]
    fn the_task_and_console_unended_lines_are_two_lines() {
        let (_, dump) = written_in_parts(
            &[
                (b"Continue? ", false),
                (b"INFO: x\n", true),
                (b"PARTIAL", true),
            ],
            &[],
        );
        let dump = String::from_utf8_lossy(&dump);
        assert!(
            !dump.contains("Continue? INFO"),
            "the console's line apart: {dump:?}"
        );
        assert!(dump.ends_with("Continue? \nPARTIAL"), "{dump:?}");
    }

    #[test]
    fn the_user_editor_is_a_format_auto_or_unset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(
            super::editor_link_format(&path, false),
            Ok(None),
            "missing file"
        );
        std::fs::write(&path, r#"{"deployments": []}"#).unwrap();
        assert_eq!(
            super::editor_link_format(&path, false),
            Ok(None),
            "missing key"
        );
        std::fs::write(&path, r#"{"settings": {"console": {"editor": "auto"}}}"#).unwrap();
        assert_eq!(super::editor_link_format(&path, false), Ok(Some(None)));
        std::fs::write(&path, r#"{"settings": {"console": {"editor": "zed"}}}"#).unwrap();
        assert_eq!(
            super::editor_link_format(&path, false),
            Ok(Some(Some(LinkFormat::parse("zed").unwrap())))
        );
        std::fs::write(
            &path,
            r#"{"settings": {"console": {"editor": "myeditor://{path}"}}}"#,
        )
        .unwrap();
        assert_eq!(
            super::editor_link_format(&path, false),
            Ok(Some(Some(LinkFormat::Template("myeditor://{path}".into()))))
        );
    }

    #[test]
    fn an_invalid_user_editor_is_a_warning_naming_the_file_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let file = path.display().to_string();
        for content in [
            r#"{"settings": {"console": {"editor": "nope"}}}"#,
            r#"{"settings": {"console": {"editor": 1}}}"#,
            "{",
            "[]",
        ] {
            std::fs::write(&path, content).unwrap();
            let warning = super::editor_link_format(&path, false).unwrap_err().text;
            assert!(warning.contains(&file), "{content}: {warning}");
        }
    }

    #[test]
    fn the_users_editor_overrides_the_repositorys_and_an_invalid_one_falls_through() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let zed = Some(Some(LinkFormat::parse("zed").unwrap()));
        let cursor = Some(Some(LinkFormat::parse("cursor").unwrap()));
        let layered = || {
            let mut warnings = Vec::new();
            let format = super::layered_editor(Some(&user), Some(&repo), |w| warnings.push(w.text));
            (format, warnings)
        };
        assert_eq!(layered(), (None, vec![]), "neither file");
        std::fs::write(&repo, r#"{"settings": {"console": {"editor": "zed"}}}"#).unwrap();
        assert_eq!(layered(), (zed.clone(), vec![]), "the repository's default");
        std::fs::write(&user, r#"{"settings": {"console": {"editor": "cursor"}}}"#).unwrap();
        assert_eq!(layered(), (cursor, vec![]), "the user's beats it");
        std::fs::write(&user, r#"{"settings": {"console": {"editor": "nope"}}}"#).unwrap();
        let (format, warnings) = layered();
        assert_eq!(format, zed, "an invalid user's falls through");
        assert!(warnings[0].contains("user.json"), "{warnings:?}");
        std::fs::write(&repo, r#"{"settings": {"console": {"editor": "nope"}}}"#).unwrap();
        let (format, warnings) = layered();
        assert_eq!(format, None);
        assert!(warnings[1].contains("repo.json"), "{warnings:?}");
        assert_eq!(super::layered_editor(None, None, |_| {}), None);
    }

    #[test]
    fn a_repositorys_editor_takes_a_name_but_no_template() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for named in ["auto", "none", "zed", "cursor"] {
            std::fs::write(
                &path,
                format!(r#"{{"settings": {{"console": {{"editor": "{named}"}}}}}}"#),
            )
            .unwrap();
            assert!(super::editor_link_format(&path, true).is_ok(), "{named}");
        }
        for refused in ["file", "kitty", "file://{path}"] {
            std::fs::write(
                &path,
                format!(r#"{{"settings": {{"console": {{"editor": "{refused}"}}}}}}"#),
            )
            .unwrap();
            for named_only in [true, false] {
                assert!(
                    super::editor_link_format(&path, named_only).is_err(),
                    "{refused} is no one's"
                );
            }
        }
        std::fs::write(
            &path,
            r#"{"settings": {"console": {"editor": "myeditor://{path}"}}}"#,
        )
        .unwrap();
        let warning = super::editor_link_format(&path, true).unwrap_err().text;
        assert!(
            warning.contains("\"myeditor://{path}\" is not auto, none or an editor's name"),
            "{warning}"
        );
        assert!(warning.contains(&path.display().to_string()), "{warning}");
        assert!(
            super::editor_link_format(&path, false).is_ok(),
            "the user's may"
        );
        let user = dir.path().join("user.json");
        let mut warnings = Vec::new();
        let format = super::layered_editor(Some(&user), Some(&path), |w| warnings.push(w.text));
        assert_eq!(format, None, "the repository's template is refused");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn no_panicking_print_macros() {
        static SRC: include_dir::Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/src");
        let found = super::panicking_print_macros(&SRC);
        assert!(
            found.is_empty(),
            "use outln!/errln!/out! instead (see CLAUDE.md):\n  {}",
            found.join("\n  ")
        );
    }
}

#[cfg(test)]
mod output_log_tests {
    use super::{Copies, Early, MAX_PENDING, OUTPUT_ANSI, OUTPUT_LOG, OutputLog, redact_shown};

    #[test]
    fn a_log_redactor_finds_a_secret_split_across_pushes() {
        let mut r = crate::out::LogRedactor::with(vec!["s3cr3tvalue".into()]);
        let mut out = r.push(b"first line\nkey s3cr3");
        assert_eq!(out, b"first line\n", "the unended line is held");
        out.extend(r.push(b"tvalue after\nnext"));
        out.extend(r.push(b" \xff end"));
        out.extend(r.finish());
        assert_eq!(out, b"first line\nkey <REDACTED> after\nnext \xff end");
        let mut r = crate::out::LogRedactor::with(vec![]);
        assert_eq!(
            r.push(b"no line end"),
            b"no line end",
            "no secrets: as it comes"
        );
        assert!(r.finish().is_empty());
    }

    #[test]
    fn a_log_redactor_finds_a_secret_a_colour_change_or_a_bad_byte_is_near() {
        let mut r = crate::out::LogRedactor::with(vec!["s3cr3tvalue".into()]);
        let mut out = r.push(b"a s3cr\x1b[31m3tvalue b\n\xff s3cr\x1b[1m3tvalue\n\xfe kept\n");
        out.extend(r.finish());
        let mut want = b"a <REDACTED>\x1b[31m b\n".to_vec();
        want.extend_from_slice("\u{FFFD} <REDACTED>\x1b[1m\n".as_bytes());
        want.extend_from_slice(b"\xfe kept\n");
        assert_eq!(out, want, "a line with no secret keeps its bytes");
    }

    #[test]
    fn a_log_redactor_holds_back_a_secret_cut_at_a_long_lines_limit() {
        let mut r = crate::out::LogRedactor::with(vec!["s3cr3tvalue".into()]);
        // Past the limit and what could begin the secret, kept back too.
        let before = MAX_PENDING + "s3cr3tvalue".len();
        let mut long = vec![b'x'; before];
        long.extend_from_slice(b"s3cr3t");
        let mut out = r.push(&long);
        assert!(
            !out.is_empty(),
            "past the limit, an unended line is written"
        );
        out.extend(r.push(b"value\n"));
        let mut want = vec![b'x'; before];
        want.extend_from_slice(b"<REDACTED>\n");
        assert_eq!(out, want);
    }

    #[test]
    fn a_log_redactor_finds_a_secret_a_colour_change_splits_at_a_long_lines_cut() {
        let secret = "s3cr3tvalue";
        for xml in [false, true] {
            let keep = if xml {
                secret.len() * super::MAX_REFERENCE
            } else {
                secret.len()
            };
            // The colour change after its first byte, its middle, and before
            // its last.
            for split in [1, secret.len() / 2, secret.len() - 1] {
                let coloured = format!("{}\x1b[31m{}", &secret[..split], &secret[split..]);
                // At every offset near the cut: the second 64 KiB read makes
                // the line longer than `MAX_PENDING`, and all but what could
                // hold a secret's start is written.
                for before in 2 * MAX_PENDING - keep - 20..2 * MAX_PENDING - keep + 5 {
                    let mut line = "x".repeat(before);
                    line.push_str(&coloured);
                    line.push_str(&"y".repeat(MAX_PENDING));
                    line.push('\n');
                    let mut r = if xml {
                        crate::out::LogRedactor::xml(vec![secret.into()])
                    } else {
                        crate::out::LogRedactor::with(vec![secret.into()])
                    };
                    let mut out = vec![];
                    for read in line.as_bytes().chunks(64 * 1024) {
                        out.extend(r.push(read));
                    }
                    out.extend(r.finish());
                    let shown = super::strip_escapes(&String::from_utf8(out).unwrap());
                    assert!(
                        !shown.contains(secret) && r.redacted(),
                        "xml {xml}, split at {split}, at {before}"
                    );
                }
            }
        }
    }

    #[test]
    fn what_a_long_line_holds_back_stays_bounded_however_many_escapes_it_has() {
        // A character shown between escapes of 6,000 bytes: holding back
        // a 64-byte secret's worth of shown text would hold 384,000.
        let secret = "k".repeat(64);
        let mut piece = "a\x1b]1337;File=inline=1:".to_string();
        piece.push_str(&"A".repeat(6000));
        piece.push('\x07');
        let line = piece.repeat(300);
        let mut r = crate::out::LogRedactor::with(vec![secret]);
        for read in line.as_bytes().chunks(64 * 1024) {
            r.push(read);
            assert!(
                r.stream.pending.len() <= 2 * MAX_PENDING,
                "{}",
                r.stream.pending.len()
            );
        }
    }

    #[test]
    fn the_files_find_a_secret_a_dropped_control_character_splits_at_a_long_lines_cut() {
        // The files drop it, so the secret is whole as they show it.
        for before in 2 * MAX_PENDING - 30..2 * MAX_PENDING - 5 {
            let (dir, mut log) = open_log(&["s3cr3tvalue"]);
            let mut line = "x".repeat(before);
            line.push_str("s3cr\x003tvalue");
            line.push_str(&"y".repeat(MAX_PENDING));
            line.push('\n');
            for read in line.as_bytes().chunks(64 * 1024) {
                log.push(read);
            }
            let (plain, _) = files(&dir);
            assert!(
                !plain.contains("s3cr3tvalue") && plain.contains("x<REDACTED>y"),
                "at {before}"
            );
        }
    }

    #[test]
    fn a_long_line_that_begins_with_the_secret_its_cut_splits_is_cut_after_it() {
        // The cut falls in the first secret's last part, so it would move to
        // the line's start; it is made after that secret instead, and what
        // the line ends with is still held back.
        let first = format!(
            "s{}3cr3tvalue{}",
            "\x1b[31m".repeat(6600),
            "\x1b[32m".repeat(6600)
        );
        for (tail, rest, want) in [
            ("s3cr", "3tvalue\n", "<REDACTED><REDACTED>\n"),
            (
                "\x1b]8;;https://h/?t=s3cr",
                "3tvalue\x1b\\link\x1b]8;;\x1b\\\n",
                // The second marker is in the link's target.
                "<REDACTED>link\n",
            ),
            ("\x1b[3", "1mok\n", "<REDACTED>ok\n"),
        ] {
            let line = format!("{first}{tail}");
            let mut r = crate::out::LogRedactor::with(vec!["s3cr3tvalue".into()]);
            let mut out = r.push(line.as_bytes());
            assert!(!out.is_empty(), "{tail:?}: the first secret is written");
            out.extend(r.push(rest.as_bytes()));
            let out = String::from_utf8(out).unwrap();
            assert!(
                !out.contains("s3cr") && !out.contains("3tvalue"),
                "{tail:?}"
            );
            assert_eq!(super::strip_escapes(&out), want, "{tail:?}");
            let (dir, mut log) = open_log(&["s3cr3tvalue"]);
            log.push(line.as_bytes());
            log.push(rest.as_bytes());
            assert_eq!(files(&dir).0, want, "{tail:?} in the files");
        }
    }

    #[test]
    fn a_long_run_of_a_secret_that_overlaps_itself_is_cut_in_one_pass() {
        // Its matches overlap into one span as long as the run: the cut is
        // made at its edge at once, not a secret's length at a time.
        for (secret, unit) in [("aaaa", "a"), ("abab", "ab")] {
            let line = unit.repeat(256 * 1024 / unit.len());
            let mut r = crate::out::LogRedactor::with(vec![secret.into()]);
            let started = std::time::Instant::now();
            let mut out = vec![];
            for read in format!("x{line}\n").as_bytes().chunks(64 * 1024) {
                out.extend(r.push(read));
            }
            out.extend(r.finish());
            // A marker for each part it is written in, and nothing of it.
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.replace("<REDACTED>", ""), "x\n", "{secret}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "{secret}: {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn a_long_line_that_begins_with_a_character_is_cut_after_it() {
        // It shows less than a secret's length, so the cut would fall in its
        // first character: it is made after it, and what could begin the
        // secret is still held back.
        let keep = "s3cr3tvalue".len() - 1;
        // Exactly past the limit and `keep` once its last byte arrives.
        let escapes = MAX_PENDING + keep + 1 - "é".len() - "s3cr3t".len();
        let fives = [0, 2, 1][escapes % 3];
        let mut line = "é".to_string();
        line.push_str(&"\x1b[31m".repeat(fives));
        line.push_str(&"\x1b[m".repeat((escapes - 5 * fives) / 3));
        line.push_str("s3cr3t");
        let (head, last) = line.split_at(line.len() - 1);
        let mut r = crate::out::LogRedactor::with(vec!["s3cr3tvalue".into()]);
        let (dir, mut log) = open_log(&["s3cr3tvalue"]);
        let mut out = r.push(head.as_bytes());
        assert!(out.is_empty(), "not past the limit yet");
        let written = r.push(last.as_bytes());
        assert_eq!(written, "é".as_bytes(), "the cut is after it");
        out.extend(written);
        out.extend(r.push(b"value\n"));
        for read in [head, last, "value\n"] {
            log.push(read.as_bytes());
        }
        let out = String::from_utf8(out).unwrap();
        assert_eq!(super::strip_escapes(&out), "é<REDACTED>\n");
        assert_eq!(files(&dir).0, "é<REDACTED>\n");
    }

    #[test]
    fn a_long_line_that_shows_nothing_holds_back_keep_bytes() {
        // The secret as written begins with the last escape's final byte.
        let line = format!("{}\x1b[31m", "\x1b[32m".repeat(MAX_PENDING / 5 + 3));
        let mut r = crate::out::LogRedactor::with(vec!["mypassword".into()]);
        let mut out = r.push(line.as_bytes());
        assert!(
            !out.is_empty(),
            "past the limit, an unended line is written"
        );
        out.extend(r.push(b"ypassword\n"));
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("ypassword"), "{:?}", &out[out.len() - 20..]);
        assert!(
            out.ends_with("<REDACTED>\n"),
            "{:?}",
            &out[out.len() - 20..]
        );
    }

    #[test]
    fn a_long_line_of_escapes_holds_back_its_shown_text_and_keep_bytes() {
        // Escapes count for none of the shown text held back, so a line of
        // them that shows less than a secret is held from where its text
        // begins, and one that shows nothing from its end; and at least
        // `keep` (one less than the secret) of its bytes is held, whole
        // escapes.
        let colour = "\x1b[31m".repeat(MAX_PENDING / 5 + 10);
        assert_eq!(super::before_shown(colour.as_bytes(), 10), colour.len());
        let line = format!("{colour}s3cr");
        assert_eq!(super::before_shown(line.as_bytes(), 10), colour.len());
        let mut r = crate::out::LogRedactor::with(vec!["s3cr3tvalue".into()]);
        let mut out = r.push(line.as_bytes());
        let held = "\x1b[31m".repeat(2);
        assert_eq!(
            out,
            &colour.as_bytes()[..colour.len() - held.len()],
            "what could begin the secret is held"
        );
        out.extend(r.push(b"3tvalue\n"));
        assert_eq!(out, format!("{colour}<REDACTED>\n").as_bytes());
    }

    #[test]
    fn a_secret_within_an_escape_is_redacted_in_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("log"), dir.path().join("log.r"));
        std::fs::write(
            &from,
            "\x1b]8;;https://h/?t=s3cr3tvalue\x1b\\link\x1b]8;;\x1b\\\n\
             \x1b]0;Bearer s3cr3tvalue\x07title\n\
             \x1b]2;never ended s3cr3tvalue\n",
        )
        .unwrap();
        let secret = vec!["s3cr3tvalue".to_string()];
        assert!(super::copy_redacted_with(&from, &to, false, secret.clone()).unwrap());
        assert_eq!(
            std::fs::read_to_string(&to).unwrap(),
            "\x1b]8;;https://h/?t=<REDACTED>\x1b\\link\x1b]8;;\x1b\\\n\
             \x1b]0;Bearer <REDACTED>\x07title\n\
             \x1b]2;never ended <REDACTED>\n"
        );
        // A coloured line with no secret, its line end aside, is as it was.
        assert!(matches!(
            super::redact_line("\x1b[1mok\x1b[0m\n", &secret, false),
            std::borrow::Cow::Borrowed("\x1b[1mok\x1b[0m\n")
        ));
        assert_eq!(
            super::redact_line("\x1b]0;s3cr3tvalue\x07", &secret, true),
            "\x1b]0;(REDACTED)\x07"
        );
        // Overlapping secrets within an escape are one redaction, a marker
        // already there is kept, and a secret is redacted in a colour
        // change or where an escape swallowed its start.
        let two = vec!["abcdef12".to_string(), "ef12ghij".to_string()];
        assert_eq!(
            super::redact_line("\x1b]0;abcdef12ghij\x07", &two, false),
            "\x1b]0;<REDACTED>\x07"
        );
        let marker = vec!["CTED".to_string()];
        assert!(matches!(
            super::redact_line("\x1b]0;t\x07 already <REDACTED> here", &marker, false),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            super::redact_line("\x1b[38;5;1234m red", &["1234".to_string()], false),
            "\x1b[38;5;<REDACTED>m red"
        );
        // A secret an escape swallowed the start of, whole though a shorter
        // or overlapping one is shown.
        for others in [
            vec![],
            vec!["3cr3tval".to_string()],
            vec!["valueXYZ12".to_string()],
        ] {
            let mut both = secret.clone();
            both.extend(others);
            let out = super::redact_line("x \x1bs3cr3tvalueXYZ12 y", &both, false);
            assert!(
                !out.contains("3cr3t") && !out.contains("ue"),
                "{both:?}: {out:?}"
            );
        }
        assert_eq!(
            super::redact_line("x \x1bs3cr3tvalue y", &secret, true),
            "x (REDACTED) y"
        );
        // Found as shown and as written at once: neither's marker changes
        // what the other reads, and one an escape took the start of goes
        // with the escape.
        for (text, secrets, want) in [
            ("1\x1b[12m2 end", vec!["12"], "<REDACTED> end"),
            ("ab\x1b[4242mcd", vec!["4242", "abcd"], "<REDACTED>"),
            (
                "xy\x1bs3cr3tvalue end",
                vec!["s3cr3tvalue", "xy3cr"],
                "<REDACTED> end",
            ),
            (
                "x \x1bs3cr3tvalue y",
                vec!["s3cr3tvalue", "DACT"],
                "x <REDACTED> y",
            ),
            (
                "tok \x1b[12s3cr3tvalue end",
                vec!["s3cr3tvalue"],
                "tok <REDACTED> end",
            ),
            (
                "a\x1b[31mb s3\x1b[1mcr3tvalue c",
                vec!["s3cr3tvalue"],
                "a\x1b[31mb <REDACTED>\x1b[1m c",
            ),
            // Touching ranges are one; kept escapes in order, once each.
            ("ab\x1b[1mcdwxyz", vec!["abcd", "wxyz"], "<REDACTED>\x1b[1m"),
            (
                "ab\x1b[1m cd\x1b[2m wx\x1b[3m yz",
                vec!["ab cd wx yz"],
                "<REDACTED>\x1b[1m\x1b[2m\x1b[3m",
            ),
            // A widened hit over one within the same escape.
            (
                "\x1b[1234s3cr3tvalue",
                vec!["1234", "s3cr3tvalue"],
                "<REDACTED>",
            ),
            // An escape that took a character's first byte.
            (
                "a \x1b\u{e9} \x1b]0;abcdef12ghij\x07",
                vec!["abcdef12", "f12ghij"],
                "a \x1b\u{e9} \x1b]0;<REDACTED>\x07",
            ),
            (
                "a \x1b\u{e9} s3\x1b[1mcr3tvalue",
                vec!["s3cr3tvalue"],
                "a \x1b\u{e9} <REDACTED>\x1b[1m",
            ),
            // A kept escape that would make what follows spell a secret.
            (
                "hun\x1b[1mter2onkey",
                vec!["hunter2", "monkey"],
                "<REDACTED>onkey",
            ),
            (
                "x\x1bsy3cr3tvalue",
                vec!["xy", "s3cr3tvalue"],
                "<REDACTED>3cr3tvalue",
            ),
            // A secret on an escape's introducer takes the escape whole.
            (
                "\x1b_Tok:abc\x1b[1mdef",
                vec!["_Tok", "abcdef"],
                "<REDACTED>\x1b[1mdef",
            ),
            // A line end stays when an escape left open goes.
            ("\x1b_Tok:abc\n", vec!["_Tok"], "<REDACTED>\n"),
        ] {
            let secrets: Vec<String> = secrets.into_iter().map(String::from).collect();
            assert_eq!(super::redact_line(text, &secrets, false), want, "{text:?}");
        }
        for swallowed in ["tok \x1bs3cr3tvalue end", "tok \x1b[12s3cr3tvalue end"] {
            assert!(
                !super::redact_line(swallowed, &secret, false).contains("3cr3tvalue"),
                "{swallowed:?}"
            );
        }
        // A cut within an escape drops a secret's start there.
        assert_eq!(
            super::redact_cut("a \x1b]8;;https://h/?t=s3cr3tval", &secret, false),
            "a \x1b]8;;https://h/?t="
        );
        assert_eq!(
            super::redact_cut("\u{e9} \x1bs3cr", &secret, false),
            "\u{e9} "
        );
        // A whole escape at the end that swallowed more than its final byte.
        for (starting, text) in [
            ("1234abcdef99", "tok \x1b[1234a"),
            ("12s3cr3tvalue", "tok \x1b[12s"),
        ] {
            assert_eq!(
                super::redact_cut(text, &[starting.to_string()], false),
                "tok "
            );
        }
        // The shown cut and the written one: the earlier.
        assert_eq!(super::redact_cut("tok s3\x1b[0m", &secret, false), "tok ");
        // A text cut after a stray escape took a character's first byte.
        assert_eq!(
            super::redact_cut("x\x1b\u{e9}s\x1b[0m3", &secret, false),
            "x\x1b\u{e9}"
        );
        // Ending in a line end: nothing begun.
        assert_eq!(
            super::redact_cut("a s3cr3tvalue\n", &secret, false),
            "a <REDACTED>\n"
        );
        // A reference begun on a line before is not cut at.
        assert_eq!(
            super::redact_cut("x &#x73\nab", &secret, true),
            "x &#x73\nab"
        );
        // An escape left open on a line before does not hide the last.
        assert_eq!(
            super::redact_cut(
                "\x1b]0;building\nexport TOKEN=s3cr3t\x1b[0mva",
                &secret,
                false
            ),
            "\x1b]0;building\nexport TOKEN="
        );
        // The end of a whole escape is no secret's start.
        for (starting, text) in [
            ("mysecretvalue", "error: failed\x1b[0m"),
            ("Kabcdefgh", "progress\x1b[K"),
            ("7abcdefgh", "text\x1b7"),
            ("\\abcdefgh", "\x1b]0;t\x1b\\"),
        ] {
            assert_eq!(
                super::redact_cut(text, &[starting.to_string()], false),
                text
            );
        }
    }

    #[test]
    fn a_redacted_copy_is_made_only_of_a_file_with_a_secret() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let secret = || vec!["s3cr3tvalue".to_string()];
        // The secret across the first 64 KiB read, and a byte that is not
        // UTF-8 in its line.
        let mut big = vec![b'x'; 64 * 1024 - 5];
        big.extend_from_slice(b" s3cr3tvalue \xff\n");
        std::fs::write(path("with"), &big).unwrap();
        std::fs::write(path("without"), b"nothing here\n").unwrap();

        let copy = path("made/with.r");
        assert!(super::copy_redacted_with(&path("with"), &copy, false, secret()).unwrap());
        let mut want = vec![b'x'; 64 * 1024 - 5];
        want.extend_from_slice(" <REDACTED> \u{FFFD}\n".as_bytes());
        assert_eq!(std::fs::read(&copy).unwrap(), want);
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "readable by its owner only");

        assert!(
            !super::copy_redacted_with(&path("without"), &path("without.r"), false, secret())
                .unwrap()
        );
        assert!(!path("without.r").exists(), "nothing to redact: no copy");
        assert!(
            !super::copy_redacted_with(&path("missing"), &path("none.r"), false, vec![]).unwrap()
        );
        assert!(!path("none.r").exists(), "no secrets: nothing read or made");

        let taken = super::copy_redacted_with(&path("with"), &path("without"), false, secret());
        assert!(taken.is_err(), "an existing copy is not replaced");
        assert_eq!(std::fs::read(path("without")).unwrap(), b"nothing here\n");
        assert!(
            super::copy_redacted_with(&path("missing"), &path("m.r"), false, secret()).is_err()
        );
        assert!(!path("m.r").exists());
    }

    #[test]
    fn a_redacted_xml_copy_stays_well_formed_and_finds_an_escaped_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let secret = || vec!["ab'cd\"ef&gh<1234".to_string()];
        let lines = [
            // Named, decimal (Go), hex, and quotes left as they are.
            "<f m=\"ab&apos;cd&quot;ef&amp;gh&lt;1234\"/>\n",
            "<f m=\"ab&#39;cd&#34;ef&amp;gh&#60;1234\"/>\n",
            "<f>ab&#x27;cd\"ef&amp;gh&lt;1234</f>\n",
            // As written in CDATA, a `]>` after it, a marker already there.
            "<![CDATA[ab'cd\"ef&gh<1234]>tail <REDACTED>]]>\n",
            "<f>no &amp; secret &#bogus; &#99999999;</f>\n",
            // A signed number is no reference.
            "<f>&#+97;b'cd\"ef&amp;gh&lt;1234</f>\n",
        ];
        std::fs::write(path("test.xml"), lines.concat()).unwrap();
        assert!(
            super::copy_redacted_with(&path("test.xml"), &path("x.r"), true, secret()).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(path("x.r")).unwrap(),
            [
                "<f m=\"(REDACTED)\"/>\n",
                "<f m=\"(REDACTED)\"/>\n",
                "<f>(REDACTED)</f>\n",
                "<![CDATA[(REDACTED)]>tail <REDACTED>]]>\n",
                "<f>no &amp; secret &#bogus; &#99999999;</f>\n",
                "<f>&#+97;b'cd\"ef&amp;gh&lt;1234</f>\n",
            ]
            .concat()
        );
        // Outside XML mode the CDATA line's secret is found, the
        // references are not read.
        assert!(
            super::copy_redacted_with(&path("test.xml"), &path("y.r"), false, secret()).unwrap()
        );
        let plain = std::fs::read_to_string(path("y.r")).unwrap();
        assert!(
            plain.contains("ab&#39;cd") && plain.contains("[<REDACTED>]>"),
            "{plain}"
        );
    }

    #[test]
    fn text_cut_short_drops_what_could_begin_a_secret() {
        let secrets = vec!["s3cr3tvalue".to_string(), "caf\u{e9}key".to_string()];
        let cut = |text: &str| super::redact_cut(text, &secrets, false);
        assert_eq!(cut("a s3cr3tvalue b s3cr3"), "a <REDACTED> b ");
        assert_eq!(cut("x caf\u{e9}"), "x ");
        assert_eq!(cut("nothing here"), "nothing here");
        assert_eq!(cut("s3cr3tvalue"), "<REDACTED>");
        // An escape at the end, within the secret's start, or cut itself.
        assert_eq!(cut("x s3cr\x1b[1m"), "x ");
        assert_eq!(cut("x s3cr\x1b[1m3t"), "x ");
        assert_eq!(cut("x s3cr\x1b[1"), "x ");
        // A character the cut split, decoded as U+FFFD.
        assert_eq!(cut("x caf\u{FFFD}"), "x ");
        // XML: references read, and one the cut split dropped.
        let xml = |text: &str| super::redact_cut(text, &secrets, true);
        assert_eq!(xml("<a m=\"s3&#99;r3\">"), "<a m=\"s3&#99;r3\">");
        assert_eq!(xml("<a m=\"s3&#99;r3"), "<a m=\"");
        assert_eq!(xml("<a m=\"s3&#9"), "<a m=\"");
        assert_eq!(xml("<a m=\"s3&#99;r3tvalue\">"), "<a m=\"(REDACTED)\">");
        // Escapes after the start, more than a fixed tail would show.
        assert_eq!(cut(&format!("x s3cr{}", "\x1b[2K".repeat(1200))), "x ");
        assert_eq!(cut(&format!("x s3cr\x1b]8;;{}", "u".repeat(6000))), "x ");
        // No secrets: the text as it is.
        assert_eq!(super::redact_cut("a\u{FFFD}", &[], true), "a\u{FFFD}");
    }

    #[test]
    fn a_long_xml_line_keeps_a_secret_its_references_spell_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let secret = || vec!["s3cr3tvalue".to_string()];
        let spelled: String = "s3cr3tvalue"
            .chars()
            .map(|c| format!("&#{};", c as u32))
            .collect();
        // The spelled secret at every offset near the first cut: the
        // second 64 KiB read makes the line longer than `MAX_PENDING`, and
        // all but what could hold a secret's start is written.
        for before in (2 * super::MAX_PENDING - 260..2 * super::MAX_PENDING - 60).step_by(3) {
            let mut line = "x".repeat(before);
            line.push_str(&spelled);
            line.push_str(&"y".repeat(super::MAX_PENDING));
            line.push('\n');
            let (from, to) = (path("t.xml"), path("t.r"));
            std::fs::write(&from, &line).unwrap();
            let _ = std::fs::remove_file(&to);
            assert!(
                super::copy_redacted_with(&from, &to, true, secret()).unwrap(),
                "{before}"
            );
            let copied = std::fs::read_to_string(&to).unwrap();
            assert!(
                copied.contains("x(REDACTED)y"),
                "the spelled secret at {before} is found"
            );
        }
        // The same with a byte that is not UTF-8 just before it.
        let mut line = "x".repeat(2 * super::MAX_PENDING - 152).into_bytes();
        line[2 * super::MAX_PENDING - 222] = 0xff;
        line.extend_from_slice(spelled.as_bytes());
        line.extend_from_slice("y".repeat(super::MAX_PENDING).as_bytes());
        let (from, to) = (path("bad.xml"), path("bad.r"));
        std::fs::write(&from, &line).unwrap();
        assert!(super::copy_redacted_with(&from, &to, true, secret()).unwrap());
        assert!(String::from_utf8_lossy(&std::fs::read(&to).unwrap()).contains("x(REDACTED)y"));
        // A secret longer than a read keeps back, spelled or not.
        let long = "k".repeat(12_000);
        for xml in [true, false] {
            let line = format!(
                "{}{long}{}\n",
                "x".repeat(2 * super::MAX_PENDING - 5000),
                "y".repeat(70_000)
            );
            let (from, to) = (path("long.xml"), path(&format!("long.{xml}")));
            std::fs::write(&from, &line).unwrap();
            assert!(
                super::copy_redacted_with(&from, &to, xml, vec![long.clone()]).unwrap(),
                "{xml}"
            );
            assert!(
                !std::fs::read_to_string(&to).unwrap().contains("kkkk"),
                "{xml}"
            );
        }
    }

    /// Its own log, not the process's, which other tests replace.
    fn open_log(secrets: &[&str]) -> (tempfile::TempDir, OutputLog) {
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets.iter().map(|s| s.to_string()).collect();
        let log = OutputLog::open(dir.path(), secrets).unwrap();
        (dir, log)
    }

    fn files(dir: &tempfile::TempDir) -> (String, String) {
        let read = |name| std::fs::read_to_string(dir.path().join(name)).unwrap();
        (read(OUTPUT_LOG), read(OUTPUT_ANSI))
    }

    fn pair(plain: &str, ansi: &str) -> (String, String) {
        (plain.into(), ansi.into())
    }

    #[test]
    fn colour_is_kept_in_one_file_and_stripped_from_the_other() {
        let (dir, mut log) = open_log(&[]);
        log.push(b"\x1b[1;32mINFO:\x1b[0m built\nplain \x1b[1m\x1b[33mbold\x1b[0m\n");
        assert_eq!(
            files(&dir),
            pair(
                "INFO: built\nplain bold\n",
                "\x1b[1;32mINFO:\x1b[0m built\nplain \x1b[1;33mbold\x1b[0m\n"
            )
        );
    }

    /// Each attribute is set and cleared on its own, and the colour is
    /// written as one sequence of what is set.
    #[test]
    fn colour_is_kept_as_its_state() {
        let (dir, mut log) = open_log(&[]);
        log.push(
            b"\x1b[1;31mA\x1b[22mB\x1b[39mC\x1b[38;5;208;48:2::1:2:3mD\x1b[49;4mE\x1b[24;39mF\n",
        );
        assert_eq!(
            files(&dir).1,
            "\x1b[1;31mA\x1b[0;31mB\x1b[0mC\x1b[38;5;208;48;2;1;2;3mD\x1b[0;4;38;5;208mE\x1b[0mF\n"
        );
    }

    /// A writer that clears each attribute (`39`, `22`) rather than
    /// resetting keeps a state of one size: its lines cost the same however
    /// many came before.
    #[test]
    fn colour_that_is_never_reset_stays_cheap() {
        let (_dir, mut log) = open_log(&[]);
        let line = b"\x1b[31mred\x1b[39m \x1b[1mbold\x1b[22m \x1b[4;32mok\x1b[24;39m\n";
        let started = std::time::Instant::now();
        for _ in 0..50_000 {
            log.push(line);
        }
        assert_eq!(log.task.style, super::Style::default());
        // Generous: the state's size is what keeps it linear.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "took {:?}",
            started.elapsed()
        );
    }

    /// Bazel's usual lines, nothing in them moving back, take no cells.
    #[test]
    fn plain_lines_are_written_as_they_are() {
        let (dir, mut log) = open_log(&["s3cr3t"]);
        log.push(b"\x1b[32mINFO:\x1b[0m From Compiling a.cc:\ta\tb s3cr3t \xe6\x97\xa5\n");
        assert_eq!(
            files(&dir),
            pair(
                "INFO: From Compiling a.cc:\ta\tb <REDACTED> 日\n",
                "\x1b[32mINFO:\x1b[0m From Compiling a.cc:\ta\tb <REDACTED> 日\n"
            )
        );
    }

    /// A cursor movement goes no further than [`super::MAX_COLUMN`], however
    /// far it asks, and never overflows.
    #[test]
    fn a_cursor_movement_is_bounded() {
        let (dir, mut log) = open_log(&[]);
        log.push(b"a\x1b[18446744073709551615Cb\n");
        log.push(b"a\x1b[20000000Cb\x1b[9999Gc\x1b[99999999999999999999Dd\n");
        let plain = files(&dir).0;
        let lines: Vec<&str> = plain.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), super::MAX_COLUMN + 1);
        assert!(lines[0].starts_with('a') && lines[0].ends_with('b'));
        assert!(lines[1].starts_with('d') && lines[1].len() <= super::MAX_COLUMN + 2);
    }

    /// An SGR sequence that is not colour (a private one, `ESC [ > 4 ; 2 m`)
    /// leaves it, and the underline's colour (58) takes its parameters.
    #[test]
    fn sequences_that_are_not_colour_leave_it() {
        let (dir, mut log) = open_log(&[]);
        log.push(b"\x1b[>4;2ma\x1b[58;5;1mb\x1b[58;2;1;2;3mc\x1b[?1md\n");
        assert_eq!(files(&dir), pair("abcd\n", "abcd\n"));
    }

    /// A line settles column by column: a wide character takes two, one
    /// half written over is gone whole, a combining mark joins the one
    /// before it, and a tab spans to the next stop of 8, kept as a tab
    /// unless written over in part.
    #[test]
    fn a_line_settles_by_column() {
        let (dir, mut log) = open_log(&[]);
        log.push("日本\rab\n".as_bytes());
        log.push("日本\r\x1b[2Ca\n".as_bytes());
        log.push("cafe\u{301}\rC\n".as_bytes());
        log.push("a\tb\r\tc\n".as_bytes());
        log.push("\tx\rab\n".as_bytes());
        log.push(b"\x1b[1Kx\n");
        assert_eq!(
            files(&dir).0,
            "ab本\n日a \nCafe\u{301}\na\tc\nab      x\nx\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_files_are_readable_by_their_user_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, _log) = open_log(&[]);
        for name in [OUTPUT_LOG, OUTPUT_ANSI] {
            let mode = std::fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }

    #[test]
    fn every_other_escape_and_control_is_dropped() {
        let (dir, mut log) = open_log(&[]);
        log.push(
            "\x1b[1A\x1b]8;;file:///a\x1b\\\x1b[31ma\x1b[0m\x1b]8;;\x1b\\\x07\x01\x7f\u{85}\u{9b} \x1b(Bb\n"
                .as_bytes(),
        );
        assert_eq!(files(&dir), pair("a b\n", "\x1b[31ma\x1b[0m b\n"));
    }

    /// A line is kept as it settled: a carriage return or a backspace moves
    /// back and what follows overwrites, an erase in line erases, the
    /// colour set before it kept, even across writes.
    #[test]
    fn carriage_returns_overwrite_in_place() {
        let (dir, mut log) = open_log(&[]);
        for part in [
            "\x1b[33m10%\r",
            "99%\x1b[0m\n",
            "spin 2\rdone\n",
            "100%\r\x1b[K9%\n",
            "ab\x08c\n",
            "end\r\n",
        ] {
            log.push(part.as_bytes());
        }
        assert_eq!(
            files(&dir),
            pair(
                "99%\ndone 2\n9%\nac\nend\n",
                "\x1b[33m99%\x1b[0m\ndone 2\n9%\nac\nend\n"
            )
        );
    }

    /// Found in the plain text, so a secret split across writes or by a
    /// colour change is redacted too, in its first character's colour.
    #[test]
    fn secrets_are_redacted_in_both() {
        let (dir, mut log) = open_log(&["s3cr3t"]);
        log.push(b"token s3cr3t\n");
        for part in ["key s3", "c\x1b[31mr3t", " after\x1b[0m\n"] {
            log.push(part.as_bytes());
        }
        assert_eq!(
            files(&dir),
            pair(
                "token <REDACTED>\nkey <REDACTED> after\n",
                "token <REDACTED>\nkey <REDACTED>\x1b[31m after\x1b[0m\n"
            )
        );
    }

    /// As in the task's record: one shorter than `MIN_SCRUBBED` would match
    /// too much that is not it.
    #[test]
    fn a_short_secret_is_not_redacted_everywhere() {
        let (dir, mut log) = open_log(&["in", ""]);
        log.push(b"defined in bazel-bin/\n");
        assert_eq!(files(&dir).0, "defined in bazel-bin/\n");
    }

    /// A secret in a piece of text is redacted as the files redact it, one
    /// a colour change splits too, the colour after it kept; text with
    /// none is left as it was.
    #[test]
    fn a_secret_in_text_is_redacted_as_shown() {
        let secrets = ["s3cr3t".to_string(), "t0k3n".to_string()];
        let shown = |text: &str| redact_shown(text, &secrets).into_owned();
        assert_eq!(shown("a s3cr3t and t0k3n"), "a <REDACTED> and <REDACTED>");
        assert_eq!(
            shown("é \x1b[1ms3c\x1b[0mr3t!"),
            "é \x1b[1m<REDACTED>\x1b[0m!"
        );
        assert!(matches!(
            redact_shown("nothing here", &secrets),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(
            redact_shown("s3cr3t", &[]),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    /// Text redacted already is redacted again unchanged, though a secret
    /// is part of the marker (`DACT`): the marker stays whole.
    #[test]
    fn redacting_again_keeps_the_marker_whole() {
        let once = redact_shown("a s3cr3t b", &["s3cr3t".to_string()]).into_owned();
        let secrets = ["DACT".to_string(), "s3cr3t".to_string()];
        assert!(matches!(
            redact_shown(&once, &secrets),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            redact_shown("DACT <REDACTED>", &secrets),
            "<REDACTED> <REDACTED>"
        );
    }

    /// An unended line past the most held back is written, but not a secret,
    /// an escape or a character the cut would split.
    #[test]
    fn a_forced_cut_splits_no_secret_escape_or_character() {
        let long = "x".repeat(MAX_PENDING);
        let (dir, mut log) = open_log(&["s3cr3t"]);
        log.push(format!("{long} s3cr").as_bytes());
        log.push(b"3t\n");
        assert_eq!(files(&dir).0, format!("{long} <REDACTED>\n"));
        let (dir, mut log) = open_log(&[]);
        log.push(format!("{long}\x1b[3").as_bytes());
        log.push(b"1mred\x1b[0m\n");
        log.push(&[long.as_bytes(), &"é".as_bytes()[..1]].concat());
        log.push(&"é".as_bytes()[1..]);
        log.push(b"\n");
        let (plain, ansi) = files(&dir);
        assert_eq!(plain, format!("{long}red\n{long}é\n"));
        assert!(
            ansi.starts_with(&format!("{long}\x1b[31mred\x1b[0m\n")),
            "{ansi}"
        );
    }

    /// The console's lines and the task's unended one are kept apart, so
    /// neither splits the other, nor a secret in it.
    #[test]
    fn the_console_does_not_split_the_tasks_line() {
        let (dir, mut log) = open_log(&["s3cr3t"]);
        log.push(b"task s3c");
        log.push_console(b"INFO: from bazel\n");
        log.push(b"r3t\n");
        assert_eq!(files(&dir).0, "INFO: from bazel\ntask <REDACTED>\n");
    }

    /// One chunk past the cap is cut at a line's end, then the note.
    #[test]
    fn each_file_stops_at_the_cap() {
        let (dir, mut log) = open_log(&[]);
        log.cap = 1 << 20;
        let line = format!("\x1b[32m{}\x1b[0m\n", "x".repeat(1000));
        log.push(line.repeat(2048).as_bytes());
        let (plain, ansi) = files(&dir);
        let text = format!("{}\n", "x".repeat(1000));
        let lines = |line: &str| (1usize << 20) / line.len();
        assert_eq!(
            plain,
            text.repeat(lines(&text)) + "\n... output.log stops here: 1 MiB\n"
        );
        assert_eq!(
            ansi,
            line.repeat(lines(&line)) + "\n... output.ansi stops here: 1 MiB\n"
        );
        log.push(b"more\n");
        assert_eq!(files(&dir).0, plain, "nothing after the note");
    }

    /// What was written before the files opened comes first, its newest
    /// bytes from a line's start; taken, the next task's starts empty.
    #[test]
    fn early_output_comes_first() {
        let mut early = Early {
            bytes: vec![],
            unlinked_end: None,
        };
        early.push(&vec![b'o'; super::MAX_EARLY], false);
        early.push(b"\n\x1b[1m-> Running build\x1b[0m\n", false);
        let (dir, mut log) = open_log(&[]);
        log.push(&early.take().0);
        log.push(b"after\n");
        assert_eq!(
            files(&dir),
            pair(
                "-> Running build\nafter\n",
                "\x1b[1m-> Running build\x1b[0m\nafter\n"
            )
        );
        assert!(early.take().0.is_empty());
    }

    /// A task's files keep what is printed after it ends, until the next
    /// task's header, which is the next task's.
    #[test]
    fn the_next_tasks_header_is_its_own() {
        let mut copies = Copies::default();
        copies.copy(b"banner\n", false, false);
        let (first, one) = open_log(&[]);
        copies.keep(one);
        copies.copy(b"first\n", false, false);
        copies.copy(b"conclusion\n", false, false);
        copies.begin_early();
        copies.copy(b"-> Running second\n", false, false);
        let (second, two) = open_log(&[]);
        copies.keep(two);
        copies.copy(b"second\n", false, false);
        assert_eq!(files(&first).0, "banner\nfirst\nconclusion\n");
        assert_eq!(files(&second).0, "-> Running second\nsecond\n");
    }

    /// A log file counts what it holds as it writes, the cap's note too, so
    /// the count is the file's; one that held something as it was opened
    /// is not counted.
    #[test]
    fn a_log_file_counts_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = super::LogFile::open(dir.path(), super::OUTPUT_ANSI).unwrap();
        log.write(b"one\ntwo\nthr", 1 << 20);
        log.write(b"ee\nfour five six seven\n", 24);
        let text = std::fs::read(dir.path().join(super::OUTPUT_ANSI)).unwrap();
        let ends = text.iter().filter(|&&b| b == b'\n').count() as u64;
        assert!(log.full);
        assert_eq!(log.count, Some((text.len() as u64, ends)));
        drop(log);
        let again = super::LogFile::open(dir.path(), super::OUTPUT_ANSI).unwrap();
        assert_eq!(again.count, None);
    }
}
