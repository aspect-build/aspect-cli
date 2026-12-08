//! The bridge: how a child aspect-cli reports to the TUI, the full screen
//! that started it (`std.process.Command.bridge()`), on a descriptor of its
//! own, never on its stdout.
//!
//! The parent makes a pipe, puts its write end on the child's fd [`FD`] and
//! names it in [`VAR`] (`{"pid": <parent>, "fd": 3, "cols": C, "rows": R,
//! "dir": D, "bg": B}`: the run folder `dir` where one could be made,
//! [`make_run_dir`], and `bg`, `light` or `dark`, where the parent's
//! terminal said its background, which the child's colours take).
//! The child (`main`, before any thread exists) takes the variable out of
//! its environment and judges it ([`judge`]): heeded only when `pid` is its
//! parent and the descriptor is open. Accepted ([`accept`]), the descriptor
//! is closed on exec, so nothing the child runs inherits it, and the CLI's
//! own output (its lines, `print()`, diagnostics, the AXL streams, its
//! children's output passed on) goes into a feed ([`route`]) rather than to
//! fds 1 and 2, still copied to the run's output files. The offer's size
//! is the screen size of the consoles it runs
//! ([`crate::engine::set_screen_size`]); as the screen is resized, the
//! parent writes the new size to the run folder ([`write_screen_size`])
//! and sends the child SIGWINCH, which takes it ([`listen_for_resizes`]).
//! The task's AXL sees the bridge as `ctx.std.bridge` ([`Bridge`]):
//! `send()` writes a message, one JSON object a line, to the descriptor,
//! and to `ui.jsonl` in the run's history entry (the owner's alone). Each
//! message is stamped with when it was sent ([`MessageLog::stamp`]: `ms` since
//! the bridge was accepted, and on some, `epoch_ms`, the wall clock then),
//! and redacted of the run's secrets as its output files are (the
//! runtime's one set, [`crate::out::secrets`], which the CLI notes as it
//! starts, a run that keeps no history included), so what the TUI shows
//! live is what it shows reopened. Each line a message carries is timed
//! by when it ended (`times`: the CLI's lines in
//! [`crate::engine::std::term::lines_linked_and_coloured`], Bazel's in
//! `build.output_feed()` with [`ms_at`]), not when it was sent. As the
//! task starts, [`send_task_start`] sends `task` and the command's `echo`.
//! `cli_lines()` drains the feed and `cli_dropped()` counts what it let
//! go; once the run hands itself over to a program (`exec()`), whose
//! output the CLI passes on into the feed, the runtime sends the feed's
//! lines itself ([`send_cli_lines_now`]). What is sent before the history
//! entry is known (a `view` as the task starts) is held and written to
//! `ui.jsonl` first once it is.
//! `ui.jsonl` keeps at most [`MAX_UI_LOG`] bytes: past them a
//! `{"t": "cut", "max_bytes": N}` line ends it, but for the `exit` after
//! it, so its head always survives. What is held before the entry is known
//! is at most [`MAX_EARLY_UI`] bytes: past them the same `cut` line
//! (`max_bytes` that cap) follows what was held.
//!
//! No part of a secret survives a cut: a CLI line cut to fit a message is
//! redacted whole before the cut, the feed's lines are drained with the
//! task's secrets, so one the feed cut ends short of a secret it split
//! ([`Feed::drain_with`]), and `redact()` lets `feature/bridge.axl` redact
//! a line before it cuts one. At the process's end [`finish`] sends what is
//! left of the feed (`{"t": "cli", "lines": ..., "times": ...}`, split to
//! stay under [`MAX_MESSAGE_BYTES`] each) and then `{"t": "exit", "code": N,
//! "cancelled": B, "closing_line_printed": C}`.
//!
//! Writes are lines under one process-wide lock, the bridge's write end
//! non-blocking, a full pipe waited on in short polls: a slow parent
//! pauses the child, never kills it, until a bound is set
//! ([`bound_sends`], [`finish_by`]), past which a write gives up. A line
//! given up on part-written is ended by its newline, which its reader
//! drops as no JSON, and from then on the bridge gets nothing but the
//! `exit`, after a count of the lines it did not get (`dropped`).
//! Once the reader is gone a write's `EPIPE` is ignored, and nothing more
//! is sent. `ui.jsonl` has a lock of its own and gets every message, so a
//! bounded end keeps its messages there though a send blocked on a full
//! pipe holds the bridge's.

use std::fs::File;
use std::io::Write;
use std::os::fd::{FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use allocative::Allocative;
use bazel::console::feed::{CUT_MARK, Feed, Source};
use derive_more::Display;
use starlark::StarlarkResultExt;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::{
    self, Heap, NoSerialize, ProvidesStaticType, Value, ValueLike, starlark_value,
};

/// The variable a bridged child is told its bridge by.
pub const VAR: &str = "ASPECT_BRIDGE";

/// The descriptor the bridge's write end is on in the child.
pub const FD: RawFd = 3;

/// The file in a run's history entry that keeps every message it sent.
pub const UI_LOG: &str = "ui.jsonl";

/// What [`VAR`] says: who started this process, where to write, the size
/// of the screen it shows this run in, and that screen's background where
/// its terminal said it (`bg`, `light` or `dark`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offer {
    pub pid: i32,
    pub fd: RawFd,
    pub cols: u16,
    pub rows: u16,
    pub bg: Option<aspect_theme::Appearance>,
}

/// [`VAR`]'s value for a child of `pid`, the bridge on [`FD`], a screen of
/// `cols` by `rows`, `dir` its run folder ([`make_run_dir`]), and `bg` the
/// background this process's terminal said it has
/// ([`crate::theme::learnt_background`]), so the child's colours are the
/// screen's.
pub fn offer_value(
    pid: u32,
    cols: u16,
    rows: u16,
    dir: Option<&Path>,
    bg: Option<aspect_theme::Appearance>,
) -> String {
    let mut offer = serde_json::json!({"pid": pid, "fd": FD, "cols": cols, "rows": rows});
    if let Some(dir) = dir.and_then(Path::to_str) {
        offer["dir"] = dir.into();
    }
    if let Some(bg) = bg {
        offer["bg"] = bg.name().into();
    }
    offer.to_string()
}

/// What every run folder's name starts with ([`make_run_dir`]), which
/// `aspect gc` sweeps once stale.
pub const RUN_DIR_PREFIX: &str = "aspect-tui-";

/// A run folder for a bridged child this process is about to start: a
/// private folder in the temp dir (`aspect-tui-<random>`, the owner's
/// alone), named in the child's offer, where a run that keeps no history
/// writes what this process follows (its builds' events: [`run_dir`]),
/// and where this process writes the screen's size each time it changes
/// ([`write_screen_size`]). This process removes it once it has read the
/// run. None where none could be made: such a run's builds are then not
/// followed, nor told of a resize.
pub fn make_run_dir() -> Option<PathBuf> {
    crate::engine::std::fs::create_temp_dir(&std::env::temp_dir(), RUN_DIR_PREFIX).ok()
}

/// The run folder [`VAR`]'s `value` names, when it is one this process may
/// write: an absolute path to a folder named as [`make_run_dir`] names
/// them, no symbolic link, owned by this process's user and closed to
/// everyone else. Read once the offer is accepted ([`set_run_dir`]).
pub fn run_dir_of(value: &str) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let json: serde_json::Value = serde_json::from_str(value).ok()?;
    let dir = PathBuf::from(json.get("dir")?.as_str()?);
    let named = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(RUN_DIR_PREFIX));
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    // SAFETY: getuid only reads this process's user.
    let uid = unsafe { libc::getuid() };
    (dir.is_absolute() && named && meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0)
        .then_some(dir)
}

/// The run folder of this bridged child ([`run_dir_of`]).
static RUN_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Note this bridged child's run folder. Once.
pub fn set_run_dir(dir: PathBuf) {
    let _ = RUN_DIR.set(dir);
}

/// The run folder this bridged child was given, if any.
pub fn run_dir() -> Option<&'static Path> {
    RUN_DIR.get().map(PathBuf::as_path)
}

/// The file in a bridged child's run folder its parent writes the screen's
/// size to each time it changes ([`write_screen_size`]), before it sends
/// the child SIGWINCH ([`listen_for_resizes`]).
pub const SCREEN_SIZE_FILE: &str = "screen_size.json";

/// Write `cols` by `rows` to `dir`'s [`SCREEN_SIZE_FILE`], as
/// `{"cols": C, "rows": R}`: written aside and renamed over it, so a reader
/// never sees part of it.
pub fn write_screen_size(dir: &Path, cols: u16, rows: u16) -> std::io::Result<()> {
    let aside = dir.join(format!("{SCREEN_SIZE_FILE}.tmp"));
    std::fs::write(
        &aside,
        serde_json::json!({"cols": cols, "rows": rows}).to_string(),
    )?;
    std::fs::rename(&aside, dir.join(SCREEN_SIZE_FILE))
}

/// The size `dir`'s [`SCREEN_SIZE_FILE`] holds, columns and rows, when it
/// holds one: both above 0.
pub fn read_screen_size(dir: &Path) -> Option<(u16, u16)> {
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join(SCREEN_SIZE_FILE)).ok()?).ok()?;
    let size = |key: &str| {
        u16::try_from(json.get(key)?.as_u64()?)
            .ok()
            .filter(|&n| n > 0)
    };
    Some((size("cols")?, size("rows")?))
}

/// For a bridged child with a run folder: from now on, on each SIGWINCH
/// (its parent's, its screen resized), take the size in the folder's
/// [`SCREEN_SIZE_FILE`] as the screen size ([`set_screen_size`]), which
/// the PTYs of the builds it runs follow. One written before this was
/// called is taken at once. Needs a Tokio runtime.
///
/// [`set_screen_size`]: crate::engine::set_screen_size
#[cfg(unix)]
pub fn listen_for_resizes() {
    use tokio::signal::unix::{SignalKind, signal};
    let Some(dir) = run_dir() else {
        return;
    };
    let Ok(mut resized) = signal(SignalKind::window_change()) else {
        return;
    };
    tokio::spawn(async move {
        loop {
            if let Some((cols, rows)) = read_screen_size(dir) {
                crate::engine::set_screen_size(cols, rows);
            }
            if resized.recv().await.is_none() {
                return;
            }
        }
    });
}

/// [`VAR`]'s value as an [`Offer`], when it is the JSON object it should
/// be: `pid` above 1, `fd` exactly [`FD`] (never a standard stream), `cols`
/// and `rows` above 0.
pub fn parse(value: &str) -> Option<Offer> {
    let json: serde_json::Value = serde_json::from_str(value).ok()?;
    let int = |key: &str| json.get(key)?.as_i64();
    let offer = Offer {
        pid: i32::try_from(int("pid")?).ok().filter(|&p| p > 1)?,
        fd: i32::try_from(int("fd")?).ok().filter(|&fd| fd == FD)?,
        cols: u16::try_from(int("cols")?).ok().filter(|&c| c > 0)?,
        rows: u16::try_from(int("rows")?).ok().filter(|&r| r > 0)?,
        bg: match json.get("bg").and_then(|b| b.as_str()) {
            Some("light") => Some(aspect_theme::Appearance::Light),
            Some("dark") => Some(aspect_theme::Appearance::Dark),
            _ => None,
        },
    };
    Some(offer)
}

/// What a process does with the bridge it was offered ([`judge`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Its parent offered it, on a descriptor that is open: a bridged child.
    Accepted(Offer),
    /// The offer names a process that is not its parent and is gone: the
    /// TUI that started it went before it began, so it runs nothing.
    ParentGone,
    /// No offer, or none to heed: an ordinary run.
    Plain,
}

/// Judge [`VAR`]'s `value`, for a process whose parent is `parent`:
/// accepted when it parses, names `parent`, and its descriptor is open
/// (`fd_open`); when it names another process that is `gone`, the run's
/// the TUI went before it began; else it is not heeded.
pub fn judge(
    value: Option<&str>,
    parent: i32,
    fd_open: impl Fn(RawFd) -> bool,
    gone: impl Fn(i32) -> bool,
) -> Verdict {
    let Some(offer) = value.and_then(parse) else {
        return Verdict::Plain;
    };
    if offer.pid == parent && fd_open(offer.fd) {
        return Verdict::Accepted(offer);
    }
    if offer.pid != parent && gone(offer.pid) {
        Verdict::ParentGone
    } else {
        Verdict::Plain
    }
}

/// Whether `fd` is an open descriptor of this process.
pub fn fd_open(fd: RawFd) -> bool {
    // SAFETY: F_GETFD only reads the descriptor's flags.
    unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
}

/// The bridge this process accepted.
struct Accepted {
    offer: Offer,
    /// When it was accepted: the `ms` of every message and line counts
    /// from it ([`ms_at`]).
    started: std::time::Instant,
    /// The bridge's write end, held for a message's whole write. Whoever
    /// holds both takes it before `log`.
    pipe: Mutex<BridgePipe>,
    /// How messages are stamped and kept in `ui.jsonl`, under a lock of its
    /// own: an end that cannot take `pipe` (a send blocked on a full pipe
    /// holds it) still keeps its messages there. The runtime's drains of
    /// the feed, and [`FINISHED`] read and set, are made under it too, so
    /// what one of its senders drained is kept whole before the `exit` or
    /// not drained at all. The task's own drain (`cli_lines()`, then
    /// `send()`) is two calls: an end forced between them leaves the lines
    /// it drained out of `ui.jsonl`, though in the output files.
    log: Mutex<MessageLog>,
    /// The CLI's own output, for `cli_lines()` and [`finish`].
    feed: Arc<Feed>,
}

/// The bridge's write end.
struct BridgePipe {
    out: File,
    /// The reader went (`EPIPE`): nothing more is written to `out`.
    gone: bool,
    /// A line given up on part-written ([`pipe_lines`]): its newline goes
    /// first, ending it as a line its reader drops (no JSON), so the next
    /// is whole.
    mid_line: bool,
    /// Set once a write gave up: how many CLI lines the bridge did not get
    /// since. Nothing but the `exit` is written from then on, after one
    /// `cli` message counting them (`dropped`).
    missed: Option<u64>,
}

/// When sends to the bridge give up on a reader that takes no more, once
/// set ([`bound_sends`]): a bound from a handed-over program's reap on what
/// it left (`process.rs`'s `hand_over_bridged`), or a bounded end's
/// deadline ([`finish_by`]). The first set holds; a write under way reads
/// it anew each poll ([`write_before`]).
static SENDS_GIVE_UP_AT: OnceLock<std::time::Instant> = OnceLock::new();

/// From now on, sends to the bridge give up at `at` where the reader takes
/// no more ([`SENDS_GIVE_UP_AT`]), a write under way included. Once; a
/// later call changes nothing.
pub fn bound_sends(at: std::time::Instant) {
    let _ = SENDS_GIVE_UP_AT.set(at);
}

/// How the bridge's messages are stamped, and the run's `ui.jsonl` that
/// keeps them.
struct MessageLog {
    /// Whether a message was stamped yet: the first carries `epoch_ms`.
    stamped: bool,
    /// The run's `ui.jsonl`, once its history entry is known.
    ui: Option<UiLog>,
    /// The run's `ui.jsonl` could not be opened: not tried again, and
    /// nothing more held for it.
    ui_failed: bool,
    /// The messages sent before the history entry was known, for `ui`
    /// once it opens, and the bytes of JSON they take: at most
    /// [`MAX_EARLY_UI`]. Past it (`early_cut`) none more is held but the
    /// `exit`, and `ui` is cut once they are written, as at its own cap.
    early: Vec<serde_json::Value>,
    early_bytes: usize,
    early_cut: bool,
}

/// The most `ui.jsonl` keeps, in bytes, before its `cut` line: as a run's
/// output files keep, well within what a run read back reads of it.
pub const MAX_UI_LOG: u64 = 64 << 20;

/// The most JSON, in bytes, of the messages held for `ui.jsonl` before the
/// run's history entry is known.
const MAX_EARLY_UI: usize = 1 << 20;

/// A run's `ui.jsonl`, open to append, and how much of [`MAX_UI_LOG`] it
/// took.
struct UiLog {
    file: File,
    written: u64,
    cap: u64,
    /// Whether it has stopped at `cap`, its `cut` line written.
    full: bool,
}

impl UiLog {
    /// Append `line`, a message's: within `cap`, else cut ([`UiLog::cut`])
    /// and nothing more, but for `exit`, the run's last message, which is
    /// always kept.
    fn append(&mut self, line: &[u8], exit: bool) {
        if !exit && (self.full || self.written + line.len() as u64 > self.cap) {
            self.cut(self.cap);
            return;
        }
        self.written += line.len() as u64;
        let _ = self.file.write_all(line);
    }

    /// End the log short, once: `{"t": "cut", "max_bytes": max}`, the cap
    /// it reached, after which only the `exit` is written.
    fn cut(&mut self, max: u64) {
        if !std::mem::replace(&mut self.full, true)
            && let Ok(cut) = json_line(&serde_json::json!({"t": "cut", "max_bytes": max}))
        {
            let _ = self.file.write_all(&cut);
        }
    }
}

impl MessageLog {
    fn new() -> MessageLog {
        MessageLog {
            stamped: false,
            ui: None,
            ui_failed: false,
            early: vec![],
            early_bytes: 0,
            early_cut: false,
        }
    }

    /// Stamp `message`, an object, with when it is sent: `ms`, the
    /// milliseconds since `started` (when the bridge was accepted,
    /// [`Accepted::started`]), on every message, so a
    /// run read back times its builds as they came; and `epoch_ms`, the
    /// wall clock (ms since 1970) at this same moment, on the first, the
    /// `task` and the `exit`, so a reader tells the time of day of any `ms`
    /// (`epoch_ms - ms` is the wall clock at `ms` 0) though one of them be
    /// lost. One clock for every message, whether the task's AXL or the
    /// runtime sent it. With `at`, the message is timed then rather than
    /// now (a handed-over run's `exit`, at the program's reap, before what
    /// it left was passed on: [`finish_by`]), its `epoch_ms` the wall
    /// clock at that `ms`.
    fn stamp(
        &mut self,
        message: &mut serde_json::Value,
        started: std::time::Instant,
        at: Option<std::time::Instant>,
    ) {
        let now = std::time::SystemTime::now();
        let sent = ms_since(std::time::Instant::now(), started);
        let ms = at.map_or(sent, |at| ms_since(at, started).min(sent));
        let clocked = !std::mem::replace(&mut self.stamped, true)
            || matches!(message["t"].as_str(), Some("task" | "exit"));
        message["ms"] = ms.into();
        if clocked {
            let epoch = now
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            message["epoch_ms"] = epoch.saturating_sub(sent - ms).into();
        }
    }

    /// Keep `message`, redacted already ([`keep_line`]), in `ui.jsonl`:
    /// written there once it is open, held until then, within
    /// [`MAX_EARLY_UI`] ([`MessageLog::early`]); nothing once it could not be
    /// opened.
    fn keep(&mut self, message: &serde_json::Value) {
        let Some(ui) = self.ui.as_mut() else {
            if self.ui_failed {
                return;
            }
            let size = json_len(message);
            if message["t"] == "exit" {
                self.early.push(message.clone());
            } else if !self.early_cut && self.early_bytes + size <= MAX_EARLY_UI {
                self.early_bytes += size;
                self.early.push(message.clone());
            } else {
                self.early_cut = true;
            }
            return;
        };
        if let Ok(line) = json_line(message) {
            ui.append(&line, message["t"] == "exit");
        }
    }

    /// Open `path` as the run's `ui.jsonl` ([`open_ui_log`]) and write the
    /// messages held for it, redacted again of the run's secrets as known
    /// now, oldest first, then, when some were let go, its `cut` line
    /// (`max_bytes`: [`MAX_EARLY_UI`]), before an `exit` held among them.
    /// One that does not open is not tried again, and what was held for it
    /// goes.
    fn open_ui_at(&mut self, path: &Path) {
        let Ok(file) = open_ui_log(path) else {
            self.ui_failed = true;
            self.early.clear();
            self.early_bytes = 0;
            return;
        };
        let written = file.metadata().map_or(0, |m| m.len());
        self.ui = Some(UiLog {
            file,
            written,
            cap: MAX_UI_LOG,
            full: false,
        });
        self.early_bytes = 0;
        // Held as they were sent: redacted again of the secrets known now.
        let secrets = crate::out::secrets();
        let (exit, held): (Vec<_>, Vec<_>) = std::mem::take(&mut self.early)
            .into_iter()
            .map(|m| redacted(&m, &secrets).unwrap_or(m))
            .partition(|m| m["t"] == "exit");
        for message in held {
            self.keep(&message);
        }
        if std::mem::take(&mut self.early_cut)
            && let Some(ui) = self.ui.as_mut()
        {
            ui.cut(MAX_EARLY_UI as u64);
        }
        for message in exit {
            self.keep(&message);
        }
    }
}

static ACCEPTED: OnceLock<Accepted> = OnceLock::new();

/// Set once [`finish`] has sent the end: the CLI's output goes to fds 1
/// and 2 again, and nothing more is sent.
static FINISHED: AtomicBool = AtomicBool::new(false);

/// Become `offer`'s bridged child: its descriptor closed on exec, so no
/// process this one starts inherits it, the CLI's own output routed into
/// the bridge's feed from now on ([`route`]), and the background the TUI's
/// terminal said it has taken as this process's terminal's
/// ([`crate::theme::learn_background`]), as the TUI's screen shows its
/// output. Once; a second offer is ignored.
pub fn accept(offer: Offer) {
    // SAFETY: setting the close-on-exec flag of a descriptor this process
    // was handed for its own use.
    unsafe {
        libc::fcntl(offer.fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    // SAFETY: the descriptor is open ([`judge`]) and is this process's to
    // own from now on, made non-blocking: a write waits on a full pipe in
    // polls that can give up ([`write_before`]).
    let out = unsafe {
        libc::fcntl(
            offer.fd,
            libc::F_SETFL,
            libc::fcntl(offer.fd, libc::F_GETFL) | libc::O_NONBLOCK,
        );
        File::from_raw_fd(offer.fd)
    };
    let started = std::time::Instant::now();
    if ACCEPTED
        .set(Accepted {
            offer,
            started,
            pipe: Mutex::new(BridgePipe {
                out,
                gone: false,
                mid_line: false,
                missed: None,
            }),
            log: Mutex::new(MessageLog::new()),
            feed: Arc::new(Feed::default()),
        })
        .is_ok()
        && let Some(bg) = offer.bg
    {
        crate::theme::learn_background(bg);
    }
}

/// `at` as the `ms` a bridged child's messages are stamped with: the
/// milliseconds since it accepted its bridge, 0 for an instant before it.
/// None for a process that is no bridged child.
pub fn ms_at(at: std::time::Instant) -> Option<u64> {
    Some(ms_since(at, ACCEPTED.get()?.started))
}

/// `at` in ms since `started`, 0 for an instant before it: the `ms` a
/// bridged child's messages and lines are timed by.
pub(crate) fn ms_since(at: std::time::Instant, started: std::time::Instant) -> u64 {
    at.saturating_duration_since(started).as_millis() as u64
}

/// The offer this process accepted, if it is a bridged child.
pub fn accepted() -> Option<Offer> {
    ACCEPTED.get().map(|a| a.offer)
}

/// Whether this process is a bridged child whose bridge's reader has gone
/// (its read end closed): its descriptor polls as an error or a hangup.
pub fn reader_gone() -> bool {
    let Some(a) = ACCEPTED.get() else {
        return false;
    };
    let mut out = libc::pollfd {
        fd: a.offer.fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: poll of one descriptor of this process's own, no wait.
    unsafe { libc::poll(&mut out, 1, 0) > 0 && out.revents & (libc::POLLERR | libc::POLLHUP) != 0 }
}

/// Take `bytes`, the CLI's own write to fd 1 or 2, into the bridge's feed,
/// when this process is a bridged child that has not finished: whether it
/// took them. The writer copies them to the output files itself. The check
/// is made under no lock (`ui.jsonl`'s, which the last drain holds, is
/// not for every write the CLI makes): bytes taken just as
/// [`finish_by`] drains the feed for the last time reach no message,
/// never written anywhere else.
pub(crate) fn route(fd: i32, bytes: &[u8]) -> bool {
    let Some(a) = ACCEPTED.get() else {
        return false;
    };
    if FINISHED.load(Ordering::SeqCst) {
        return false;
    }
    a.feed.write(
        if fd == 1 {
            Source::Stdout
        } else {
            Source::Stderr
        },
        bytes,
    );
    true
}

/// Send `message` as one line, to the bridge and to the run's `ui.jsonl`
/// (held for it until the run's history entry is known), stamped with when
/// it was sent ([`MessageLog::stamp`]): written as [`pipe_lines`] writes,
/// waiting while the pipe is full, until a bound where one is set. A
/// reader gone is no error: the line still goes to `ui.jsonl`. Nothing
/// once [`finish`] has sent the end, or in a process that is no bridged
/// child. A `build` or `view` message notes that the run has its run view
/// ([`has_view`]).
pub fn send(message: serde_json::Value) -> std::io::Result<()> {
    let Some(a) = ACCEPTED.get() else {
        return Ok(());
    };
    if FINISHED.load(Ordering::SeqCst) {
        return Ok(());
    }
    if matches!(message["t"].as_str(), Some("build" | "view")) {
        HAS_VIEW.store(true, Ordering::SeqCst);
    }
    let mut pipe = a.pipe.lock().unwrap_or_else(|p| p.into_inner());
    let line = {
        let mut log = a.log.lock().unwrap_or_else(|p| p.into_inner());
        if FINISHED.load(Ordering::SeqCst) {
            return Ok(());
        }
        keep_line(a, &mut log, message, None)?
    };
    pipe_lines(a, &mut pipe, &[line], GiveUp::WhenBounded)
}

/// Set once this bridged child sent a `build` or `view` message: the
/// TUI shows its run in its run view.
static HAS_VIEW: AtomicBool = AtomicBool::new(false);

/// Whether this process is a bridged child whose run has its run view in
/// the TUI ([`send`]), which its record keeps (`display: "view"`).
pub fn has_view() -> bool {
    HAS_VIEW.load(Ordering::SeqCst)
}

/// The `display=` of the task this bridged child runs
/// ([`set_task_display`]).
static TASK_DISPLAY: OnceLock<&'static str> = OnceLock::new();

/// Note the `display=` of the task this bridged child runs (`"pane"`,
/// `"view"` or `"terminal"`), for its record ([`display`]). The first
/// note holds.
pub fn set_task_display(display: &'static str) {
    let _ = TASK_DISPLAY.set(display);
}

/// The variable the TUI marks a run it gives the terminal to by
/// (`task(display = "terminal")`), set to `"terminal"`: that run is no
/// bridged child, yet its record says how the TUI showed it.
pub const DISPLAY_VAR: &str = "ASPECT_TUI_DISPLAY";

/// Set once this process found itself marked as a run the TUI gave the
/// terminal to ([`set_on_terminal`]).
static ON_TERMINAL: AtomicBool = AtomicBool::new(false);

/// Note that the TUI gave this run the terminal ([`DISPLAY_VAR`]), for its
/// record ([`display`]).
pub fn set_on_terminal() {
    ON_TERMINAL.store(true, Ordering::SeqCst);
}

/// How the TUI shows this run, as its record keeps it (`display`):
/// `"view"` once it has its run view ([`has_view`]), else its
/// task's `display=` ([`set_task_display`], `"pane"` when not noted);
/// `"terminal"` for a run the TUI gave the terminal to
/// ([`set_on_terminal`]). None for a run the TUI does not show.
pub fn display() -> Option<&'static str> {
    if ACCEPTED.get().is_none() {
        return ON_TERMINAL.load(Ordering::SeqCst).then_some("terminal");
    }
    if has_view() {
        return Some("view");
    }
    Some(TASK_DISPLAY.get().copied().unwrap_or("pane"))
}

/// A message kept in `ui.jsonl`, for the bridge: its line, how many CLI
/// lines it carries, and whether it is the `exit`.
struct Outgoing {
    line: Vec<u8>,
    cli_lines: u64,
    exit: bool,
}

/// `message` stamped ([`MessageLog::stamp`], `ms` since the bridge's
/// [`Accepted::started`], or at `at`), redacted of the run's secrets
/// ([`crate::out::secrets`]: its typed variables' values from the start,
/// its secret flags' once its flags are read) and kept in `ui.jsonl`
/// ([`MessageLog::keep`]), `log` held by the caller: what to write to the
/// bridge ([`pipe_lines`]), so the TUI shows live what a run reopened
/// shows.
fn keep_line(
    a: &Accepted,
    log: &mut MessageLog,
    mut message: serde_json::Value,
    at: Option<std::time::Instant>,
) -> std::io::Result<Outgoing> {
    log.open_ui();
    log.stamp(&mut message, a.started, at);
    let shown = redacted(&message, &crate::out::secrets());
    let message = shown.as_ref().unwrap_or(&message);
    let line = json_line(message)?;
    log.keep(message);
    Ok(Outgoing {
        line,
        cli_lines: match message["t"].as_str() {
            Some("cli") => message["lines"].as_array().map_or(0, |l| l.len() as u64),
            _ => 0,
        },
        exit: message["t"] == "exit",
    })
}

/// When a write to the bridge gives up on a full pipe ([`write_before`]).
#[derive(Clone, Copy)]
enum GiveUp {
    /// At [`SENDS_GIVE_UP_AT`], read anew each poll; never while unset.
    WhenBounded,
    /// At this, a bounded end's own deadline ([`finish_by`]).
    At(std::time::Instant),
}

impl GiveUp {
    fn at(self) -> Option<std::time::Instant> {
        match self {
            GiveUp::WhenBounded => SENDS_GIVE_UP_AT.get().copied(),
            GiveUp::At(at) => Some(at),
        }
    }
}

/// Write `lines`, kept already ([`keep_line`]), to the bridge, `pipe` held
/// by the caller, each whole, waiting while the pipe is full until
/// `give_up`. Past it, the bridge falls behind ([`BridgePipe::missed`]): a
/// line part-written is ended by its newline before the next
/// ([`BridgePipe::mid_line`]), and of the rest only the `exit` is written,
/// after one `cli` message counting the lines left out (`dropped`), which
/// the TUI says reached the history alone; `ui.jsonl` has them all. Once
/// the reader went, nothing.
fn pipe_lines(
    a: &Accepted,
    pipe: &mut BridgePipe,
    lines: &[Outgoing],
    give_up: GiveUp,
) -> std::io::Result<()> {
    for out in lines {
        if pipe.gone {
            return Ok(());
        }
        if let Some(missed) = pipe.missed.as_mut()
            && !out.exit
        {
            *missed += out.cli_lines;
            continue;
        }
        if pipe.mid_line {
            match write_before(&mut pipe.out, b"\n", give_up) {
                (_, Ok(())) => pipe.mid_line = false,
                (_, Err(e)) => return gone_on(pipe, e),
            }
        }
        if let Some(missed) = pipe.missed.filter(|&n| n > 0) {
            let ms = ms_since(std::time::Instant::now(), a.started);
            let count = serde_json::json!({"t": "cli", "lines": [], "times": [], "dropped": missed, "ms": ms});
            if let Ok(count) = json_line(&count) {
                match write_before(&mut pipe.out, &count, give_up) {
                    (_, Ok(())) => pipe.missed = Some(0),
                    (written, Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
                        pipe.mid_line = written > 0;
                        return Ok(());
                    }
                    (_, Err(e)) => return gone_on(pipe, e),
                }
            }
        }
        match write_before(&mut pipe.out, &out.line, give_up) {
            (_, Ok(())) => {}
            (written, Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
                pipe.mid_line = written > 0;
                *pipe.missed.get_or_insert(0) += out.cli_lines;
            }
            (_, Err(e)) => return gone_on(pipe, e),
        }
    }
    Ok(())
}

/// After `e`, a write to the bridge's pipe that failed: a reader gone
/// (`EPIPE`) marks it so, a write that ran out of time is no error, and
/// any other error is the caller's.
fn gone_on(pipe: &mut BridgePipe, e: std::io::Error) -> std::io::Result<()> {
    match e.kind() {
        std::io::ErrorKind::BrokenPipe => {
            pipe.gone = true;
            Ok(())
        }
        std::io::ErrorKind::TimedOut => Ok(()),
        _ => Err(e),
    }
}

/// How long one poll of a full bridge waits before a write looks again
/// whether to give up ([`write_before`]).
const FULL_PIPE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Write `bytes` to `out`, the bridge's non-blocking write end, whole, a
/// full pipe polled in [`FULL_PIPE_POLL`]s until `give_up` (read anew each
/// poll, so a bound set while this waits holds it too): past it,
/// `TimedOut`. How many of them went, and how it ended.
fn write_before(out: &mut File, bytes: &[u8], give_up: GiveUp) -> (usize, std::io::Result<()>) {
    use std::os::fd::AsRawFd;
    let mut written = 0;
    while written < bytes.len() {
        match out.write(&bytes[written..]) {
            Ok(n) => written += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let mut wait = FULL_PIPE_POLL;
                if let Some(at) = give_up.at() {
                    let left = at.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return (written, Err(std::io::ErrorKind::TimedOut.into()));
                    }
                    wait = wait.min(left);
                }
                let mut room = libc::pollfd {
                    fd: out.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: poll of one descriptor the bridge's pipe owns.
                unsafe { libc::poll(&mut room, 1, wait.as_millis().max(1) as i32) };
            }
            Err(e) => return (written, Err(e)),
        }
    }
    (written, Ok(()))
}

impl MessageLog {
    /// Open the run's `ui.jsonl` once its history entry is known
    /// ([`crate::out::kept_output`], [`MessageLog::open_ui_at`]), unless it
    /// could not be opened before.
    fn open_ui(&mut self) {
        if self.ui.is_none()
            && !self.ui_failed
            && let Some((ansi, _)) = crate::out::kept_output()
        {
            self.open_ui_at(&ansi.with_file_name(UI_LOG));
        }
    }
}

/// `path`, a run's `ui.jsonl`, opened to append, made the owner's alone
/// (mode 0600) when it is created: it keeps what the run showed, as its
/// output files do.
fn open_ui_log(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

/// `value` as one line of JSON, its newline included.
fn json_line(value: &serde_json::Value) -> serde_json::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    Ok(line)
}

/// The fields of each kind of message that are the protocol's: what says
/// what a message is or counts (`t`, `ms`, the task ID, `verb`, `kinds`,
/// counts, exit codes, the paths the TUI opens), kept as sent, so a secret
/// that is also one of its words (`exit`, `lines`, `build`) cannot change
/// what a message is. Every other field, a kind's own or one added later,
/// and every field of a kind not named here, is redacted ([`redacted`]).
const PROTOCOL_FIELDS: &[(&str, &[&str])] = &[
    ("task", &["id"]),
    (
        "frame",
        &[
            "kinds",
            "bazel",
            "seqs",
            "times",
            "cli_times",
            "dropped",
            "all_actions",
        ],
    ),
    ("cli", &["dropped", "times"]),
    ("events", &["path"]),
    ("attempt_end", &["exit_code"]),
    ("end", &["log", "log_kept"]),
    ("build", &["verb"]),
    ("exit", &["code", "cancelled", "closing_line_printed"]),
    ("cut", &["max_bytes"]),
];

/// The fields every kind of message keeps: what it is and when it was sent.
const ALWAYS_KEPT_FIELDS: &[&str] = &["t", "ms", "epoch_ms"];

/// A tip's fields that say what it is, kept; its others (`title`, `body`,
/// `key`, which Bazel's output can give, `vars` and the like) are redacted,
/// the keys of their maps too.
const TIP_PROTOCOL_FIELDS: &[&str] = &[
    "id",
    "severity",
    "type",
    "surfaces",
    "show",
    "max_shown",
    "combine_across_tasks",
    "_occurrence",
];

/// `message` with each of `secrets` redacted, as the output files redact
/// them, a secret a colour change splits too ([`crate::out::redact_shown`]),
/// in every field that is not the protocol's ([`PROTOCOL_FIELDS`]): every
/// string under it, and the keys of the maps under it (a task update's
/// data below its fixed keys, a tip's `vars`); never a message's own keys,
/// a task update's `data` keys or a tip's. None when there was nothing to
/// redact.
fn redacted(message: &serde_json::Value, secrets: &[String]) -> Option<serde_json::Value> {
    use serde_json::Value;
    fn text(s: &str, secrets: &[String], changed: &mut bool) -> String {
        let shown = crate::out::redact_shown(s, secrets);
        *changed |= matches!(shown, std::borrow::Cow::Owned(_));
        shown.into_owned()
    }
    /// Every string in `value` and every key below it.
    fn walk(value: &Value, secrets: &[String], changed: &mut bool) -> Value {
        match value {
            Value::String(s) => Value::String(text(s, secrets, changed)),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| walk(item, secrets, changed))
                    .collect(),
            ),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| (text(k, secrets, changed), walk(v, secrets, changed)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    /// An object whose own keys are kept: each value walked, but those
    /// `kept` names, kept as they are.
    fn keyed(
        fields: &serde_json::Map<String, Value>,
        kept: &[&str],
        secrets: &[String],
        changed: &mut bool,
    ) -> Value {
        Value::Object(
            fields
                .iter()
                .map(|(k, v)| {
                    let v = if kept.contains(&k.as_str()) {
                        v.clone()
                    } else {
                        walk(v, secrets, changed)
                    };
                    (k.clone(), v)
                })
                .collect(),
        )
    }
    /// The keys in `value`, however deep, its values kept: a map whose
    /// values come from a fixed set (`disk`, `remote`, counts).
    fn keys_only(value: &Value, secrets: &[String], changed: &mut bool) -> Value {
        match value {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| keys_only(item, secrets, changed))
                    .collect(),
            ),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| (text(k, secrets, changed), keys_only(v, secrets, changed)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    /// A field of a message of kind `kind`: a task update's `data` keeps
    /// its own keys; a tip keeps its own keys and what says what it is; the
    /// execution log's counts (`spawns`) keep `delta`'s own keys and
    /// `log_kinds`' (counters by kind), the keys under the rest (`runners`,
    /// `log_runners`: runners and paths) redacted, their values kept, and
    /// `actions` (paths to a kind) their keys alone.
    fn field(
        kind: &str,
        name: &str,
        value: &Value,
        secrets: &[String],
        changed: &mut bool,
    ) -> Value {
        match (kind, name, value) {
            ("spawns", "delta", Value::Object(fields)) => Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| {
                        let v = if k == "log_kinds" {
                            v.clone()
                        } else {
                            keys_only(v, secrets, changed)
                        };
                        (k.clone(), v)
                    })
                    .collect(),
            ),
            ("spawns", "actions", _) => keys_only(value, secrets, changed),
            (_, "data", Value::Object(fields)) => keyed(fields, &[], secrets, changed),
            (_, "tips", Value::Array(tips)) => Value::Array(
                tips.iter()
                    .map(|tip| match tip {
                        Value::Object(fields) => {
                            keyed(fields, TIP_PROTOCOL_FIELDS, secrets, changed)
                        }
                        other => walk(other, secrets, changed),
                    })
                    .collect(),
            ),
            _ => walk(value, secrets, changed),
        }
    }
    if secrets.is_empty() {
        return None;
    }
    let Value::Object(fields) = message else {
        return None;
    };
    let kind = fields.get("t").and_then(Value::as_str).unwrap_or_default();
    let protocol = PROTOCOL_FIELDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(&[][..], |(_, f)| *f);
    let mut changed = false;
    let shown: serde_json::Map<String, Value> = fields
        .iter()
        .map(|(k, v)| {
            let v = if ALWAYS_KEPT_FIELDS.contains(&k.as_str()) || protocol.contains(&k.as_str()) {
                v.clone()
            } else {
                field(kind, k, v, secrets, &mut changed)
            };
            (k.clone(), v)
        })
        .collect();
    changed.then_some(Value::Object(shown))
}

/// The most JSON, in bytes, the lines of one `cli` message [`finish`] sends
/// take, so a message stays well within the line a reader keeps
/// (`Readable.poller()`'s 16 MiB). `feature/bridge.axl` keeps its own
/// messages under the same.
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;

/// Lines the CLI's feed let go since `cli_dropped()` last took them: past
/// its [`bazel::console::feed::MAX_LINES`] between drains.
static CLI_DROPPED: AtomicU64 = AtomicU64::new(0);

/// The CLI's own lines since the last drain, each `[line, links, coloured,
/// seq, ms]` (`term::lines_linked_and_coloured`), `ms` when it ended, a
/// line the feed cut ending short of any of `secrets` it split
/// ([`Feed::drain_with`]); with `ended`, a line still being written too.
/// Those the feed let go meanwhile are added to [`CLI_DROPPED`]. Empty in
/// a process that is no bridged child.
fn cli_lines(ended: bool, secrets: &[String]) -> Vec<serde_json::Value> {
    let Some(a) = ACCEPTED.get() else {
        return vec![];
    };
    if ended {
        a.feed.finish(Source::Stdout);
        a.feed.finish(Source::Stderr);
    }
    let drained = a.feed.drain_with(secrets);
    CLI_DROPPED.fetch_add(drained.dropped, Ordering::SeqCst);
    match crate::engine::std::term::lines_linked_and_coloured(drained, a.started) {
        serde_json::Value::Array(lines) => lines,
        _ => vec![],
    }
}

/// The JSON bytes `value` takes.
fn json_len(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

/// `entry`, a CLI line (`[line, links, coloured, seq, ms]`), cut to take
/// at most `room` bytes of JSON where it alone would take more: its text
/// redacted of `secrets` whole ([`crate::out::redact_shown`]), as a cut
/// could split one where no later redaction would find it, then cut to a
/// share of `room` (no character is more than eight bytes as JSON writes
/// it) with `…` where it was cut, its links dropped and its coloured form
/// the cut text, as `feature/bridge.axl` cuts its lines.
fn fit_line(entry: &mut serde_json::Value, room: usize, secrets: &[String]) {
    if json_len(entry) <= room {
        return;
    }
    let Some(parts) = entry.as_array_mut().filter(|p| p.len() >= 3) else {
        return;
    };
    let text = crate::out::redact_shown(parts[0].as_str().unwrap_or_default(), secrets);
    let cut: String = text.chars().take((room / 8).max(1)).collect::<String>() + CUT_MARK;
    parts[0] = serde_json::Value::String(cut.clone());
    parts[1] = serde_json::json!([]);
    parts[2] = serde_json::Value::String(cut);
}

/// `lines` (`[line, links, coloured, seq, ms]` each) as `{"t": "cli",
/// "lines": [...], "times": [...]}` messages, each line as the wire has it
/// and their times as runs ([`take_times`]), whose lines take at most
/// `cap` bytes of JSON each: a burst as several, a line longer than one
/// cut, redacted of `secrets` first ([`fit_line`]). `dropped`, when
/// there are any, goes on the first as `dropped`: the feed let go the
/// oldest of its lines, before these; with no lines and nothing dropped,
/// none.
fn cli_messages(
    lines: Vec<serde_json::Value>,
    dropped: u64,
    cap: usize,
    secrets: &[String],
) -> Vec<serde_json::Value> {
    let mut batches: Vec<Vec<serde_json::Value>> = vec![];
    let mut size = 0;
    for mut line in lines {
        fit_line(&mut line, cap, secrets);
        let cost = json_len(&line);
        match batches.last_mut() {
            Some(batch) if size + cost <= cap => batch.push(line),
            _ => {
                batches.push(vec![line]);
                size = 0;
            }
        }
        size += cost;
    }
    if batches.is_empty() && dropped > 0 {
        batches.push(vec![]);
    }
    batches
        .into_iter()
        .enumerate()
        .map(|(i, mut lines)| {
            let times = take_times(&mut lines);
            let mut message = serde_json::json!({"t": "cli", "lines": lines, "times": times});
            if i == 0 && dropped > 0 {
                message["dropped"] = dropped.into();
            }
            message
        })
        .collect()
}

/// The times of `entries` (each a CLI line, `[line, links, coloured, seq,
/// ms]`, its `ms` when it ended) as runs, `[[ms, count], ...]` in order, a
/// run of lines ended in the same millisecond one pair; each entry left as
/// a message carries it, `[line, links, coloured, seq]`.
fn take_times(entries: &mut [serde_json::Value]) -> serde_json::Value {
    let mut runs: Vec<(u64, u64)> = vec![];
    for entry in entries.iter_mut() {
        let ms = entry
            .as_array_mut()
            .and_then(|parts| parts.pop())
            .and_then(|m| m.as_u64())
            .unwrap_or_default();
        match runs.last_mut() {
            Some((last, n)) if *last == ms => *n += 1,
            _ => runs.push((ms, 1)),
        }
    }
    serde_json::json!(runs)
}

/// End the bridge, once, after everything this process prints: what is
/// left of the CLI's own output (`{"t": "cli", "lines": [...]}` messages of
/// at most [`MAX_MESSAGE_BYTES`] of lines each, the first with `dropped`
/// when the feed let lines go, when there is any), then `{"t": "exit",
/// "code": N, "cancelled": B}` ([`exit_message`]), `cancelled` whether the
/// run was stopped as its root token records it. From then on the CLI's
/// own output goes to fds 1 and 2 again; a handed-over program's still
/// coming reaches no feed from then on (`process.rs`'s
/// `forward_to_bridge`). With `wait` the end takes as long as it takes,
/// as any send does; without it (a forced exit) [`END_BOUND`] at
/// most ([`finish_by`]). Nothing, and no wait on the stop's watcher, for a
/// process with no bridge.
pub fn finish(wait: bool, code: u8) {
    if ACCEPTED.get().is_none() {
        return;
    }
    finish_by(
        (!wait).then(|| std::time::Instant::now() + END_BOUND),
        code,
        root_cancelled(),
        None,
    );
}

/// [`finish`], `cancelled` as a caller that judged the stop itself says
/// (a run that handed itself over to a program counts a stop that reached
/// this process, [`crate::engine::cancellation::stop_noted`], before its
/// watcher recorded it, as its record does; a bad `--tui` argument, before
/// any handler, a SIGINT held blocked,
/// [`crate::engine::cancellation::blocked_stop_pending`]), its `exit`
/// timed at `reaped_at` where given (a handed-over program's reap, before
/// what it left was passed on).
///
/// With `by`, the whole end is over by then, for a caller about to exit:
/// sends give up at it ([`bound_sends`], where no earlier bound was set),
/// so one holding the bridge's pipe lets it go; the pipe is waited for
/// until then, the end's own writes giving up at `by` ([`pipe_lines`]);
/// and where it never comes, the end goes to `ui.jsonl` alone, which has a
/// lock of its own, the TUI reading the run's end from how the process
/// exited. Either way `ui.jsonl` gets every message of the end, after all
/// a sender drained ([`MessageLog`]'s lock). A message cut short on the
/// bridge by the process exiting while a send was writing it is dropped by
/// its reader as a line that is no JSON (`child.axl`'s `json.try_decode`).
pub fn finish_by(
    by: Option<std::time::Instant>,
    code: u8,
    cancelled: bool,
    reaped_at: Option<std::time::Instant>,
) {
    let Some(a) = ACCEPTED.get() else {
        return;
    };
    if let Some(by) = by {
        bound_sends(by);
    }
    let mut pipe = match by {
        None => Some(a.pipe.lock().unwrap_or_else(|p| p.into_inner())),
        Some(by) => loop {
            match a.pipe.try_lock() {
                Ok(p) => break Some(p),
                Err(std::sync::TryLockError::Poisoned(p)) => break Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) if std::time::Instant::now() < by => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(std::sync::TryLockError::WouldBlock) => break None,
            }
        },
    };
    let lines = {
        let mut log = a.log.lock().unwrap_or_else(|p| p.into_inner());
        if FINISHED.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut lines = drain_and_keep_cli_lines(a, &mut log, true);
        lines.extend(keep_line(
            a,
            &mut log,
            exit_message(code, cancelled),
            reaped_at,
        ));
        lines
    };
    if let Some(pipe) = pipe.as_deref_mut() {
        let give_up = by.map_or(GiveUp::WhenBounded, GiveUp::At);
        let _ = pipe_lines(a, pipe, &lines, give_up);
    }
}

/// How long the bridge's end takes at most where it is bounded: a forced
/// end ([`finish`] without `wait`), and the end of a run whose handed-over
/// program ended (`process.rs`'s `hand_over_bridged`, once what the program
/// left was passed on).
pub const END_BOUND: std::time::Duration = std::time::Duration::from_millis(500);

/// Wait for this process's exit, which another thread has under way (a
/// stop ending the run, or the program's end being passed on). Never
/// returns.
pub fn park_until_exit() -> ! {
    loop {
        std::thread::park();
    }
}

/// The CLI's lines that ended since the last drain, sent now, as
/// `feature/bridge.axl`'s hooks send them while the task's AXL runs: for a
/// run whose AXL runs no more, handed over to a program whose output the
/// CLI passes on (`process.rs`'s `hand_over_bridged`). False once finished
/// ([`finish_by`]), and in a process that is no bridged child.
pub fn send_cli_lines_now() -> bool {
    let Some(a) = ACCEPTED.get() else {
        return false;
    };
    let mut pipe = a.pipe.lock().unwrap_or_else(|p| p.into_inner());
    let lines = {
        let mut log = a.log.lock().unwrap_or_else(|p| p.into_inner());
        if FINISHED.load(Ordering::SeqCst) {
            return false;
        }
        drain_and_keep_cli_lines(a, &mut log, false)
    };
    let _ = pipe_lines(a, &mut pipe, &lines, GiveUp::WhenBounded);
    true
}

/// The CLI's own lines since the last drain (with `ended`, a line still
/// being written too: what is left of them), as [`cli_messages`] of at
/// most [`MAX_MESSAGE_BYTES`] each, kept in `ui.jsonl` ([`keep_line`]),
/// `log` held by the caller: what to write to the bridge.
fn drain_and_keep_cli_lines(a: &Accepted, log: &mut MessageLog, ended: bool) -> Vec<Outgoing> {
    let secrets = crate::out::secrets();
    let lines = cli_lines(ended, &secrets);
    let dropped = CLI_DROPPED.swap(0, Ordering::SeqCst);
    cli_messages(lines, dropped, MAX_MESSAGE_BYTES, &secrets)
        .into_iter()
        .filter_map(|message| keep_line(a, log, message, None).ok())
        .collect()
}

/// Where a bridged run is in handing itself over to a program
/// (`Command.exec()`, run as this process's child: `process.rs`'s
/// `hand_over_bridged`), one value every thread asks ([`HAND_OVER`]):
///
/// - `Idle` to `Starting`: the run is about to start it
///   ([`begin_hand_over`]), a stop then the program's to get, which the
///   signal watch waits out ([`handing_over`]); back to `Idle` where it
///   could not start ([`hand_over_failed`]).
/// - `Starting` to `Running`: it runs ([`handed_over_to`]).
/// - `Running` to `Exited`: the thread waiting on it saw it exit, before
///   reaping it ([`claim_program_exit`]), so the run ends with its code.
/// - `Running` to `Killing`: a stop it outlasted ends the run with the
///   stop's code instead, killing it ([`end_handed_over`]). The first of
///   these two claims wins, never a race between them.
/// - `Exited` to `Reaped`: the waiting thread reaped it, its pid free for
///   another process ([`note_program_reaped`]), and passes on what it left.
/// - `Idle` or `Starting` to `Closed`: a stop's backstop ends the run, no
///   program running ([`close_hand_over`]); no program starts from then
///   on, and one whose spawn was under way is killed as it starts
///   ([`handed_over_to`]), or with this process's group once it exited.
///
/// A stop that asks for the run's end once the program exited (`Exited`,
/// `Reaped`, or `Running` with its exit not yet seen) is noted
/// ([`handed_over_end_asked`]), which hurries that end, the run's code
/// still the program's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    Starting,
    Running(i32),
    Killing(i32),
    Exited(i32),
    Reaped,
    Closed,
}

/// The hand-over ([`Stage`]), whether a stop asked for its end once the
/// program exited, and the stop passed on to it ([`pass_stop_once`]).
struct HandOver {
    stage: Stage,
    end_asked: bool,
    stop_passed_at: Option<std::time::Instant>,
}

/// The one hand-over state. Every change, and a signal passed on to the
/// program with the check before it ([`pass_stop_once`]), is made under
/// its lock, so a signal goes only to a program not yet reaped, whose pid
/// is its own. [`end_handed_over`]'s SIGKILL comes after the lock: the
/// stage is `Killing` by then, whose program the waiting thread never
/// claims, so never reaps ([`claim_program_exit`]). Nothing that can block
/// runs under it.
static HAND_OVER: Mutex<HandOver> = Mutex::new(HandOver {
    stage: Stage::Idle,
    end_asked: false,
    stop_passed_at: None,
});

fn hand_over() -> std::sync::MutexGuard<'static, HandOver> {
    HAND_OVER.lock().unwrap_or_else(|p| p.into_inner())
}

/// A bridged run is about to start the program it hands itself over to
/// ([`Stage`]: `Starting`): whether it may, false once a stop's backstop
/// closed the hand-over (`Closed`).
pub fn begin_hand_over() -> bool {
    let mut state = hand_over();
    if state.stage == Stage::Closed {
        return false;
    }
    state.stage = Stage::Starting;
    true
}

/// The program a bridged run was handing itself over to could not start:
/// the run goes on as if it never tried ([`Stage`]: `Idle`), unless the
/// hand-over was closed meanwhile.
pub fn hand_over_failed() {
    let mut state = hand_over();
    if state.stage == Stage::Starting {
        state.stage = Stage::Idle;
    }
}

/// The program a bridged run handed itself over to runs as `pid`
/// ([`Stage`]: `Running`): whether it may, false where a stop's backstop
/// closed the hand-over while it started, for the caller to kill it.
pub fn handed_over_to(pid: i32) -> bool {
    let mut state = hand_over();
    if state.stage == Stage::Closed {
        return false;
    }
    state.stage = Stage::Running(pid);
    true
}

/// The program a bridged run handed itself over to has been reaped
/// ([`Stage`]: `Reaped`).
pub fn note_program_reaped() {
    hand_over().stage = Stage::Reaped;
}

/// For a stop's backstop: close the hand-over where no program runs
/// ([`Stage`]: `Idle` or `Starting` to `Closed`), so none starts from
/// then on. Where it was starting, the program may be spawned in the
/// moment before this process exits, too late to be killed by the run
/// that started it: everything left in this process's group is killed
/// once it has exited ([`kill_group_after_exit`]). Whether it closed (or
/// was closed already); false where a program was handed over to, whose
/// end is [`end_handed_over`]'s.
#[cfg(unix)]
pub fn close_hand_over() -> bool {
    let was = {
        let mut state = hand_over();
        let was = state.stage;
        match was {
            Stage::Idle | Stage::Starting | Stage::Closed => state.stage = Stage::Closed,
            _ => return false,
        }
        was
    };
    // SAFETY: getpgrp and getpid only read this process's ids.
    if was == Stage::Starting && unsafe { libc::getpgrp() == libc::getpid() } {
        kill_group_after_exit();
    }
    true
}

/// Whether a bridged run is starting the program it hands itself over to.
pub fn handing_over() -> bool {
    hand_over().stage == Stage::Starting
}

/// Whether this run handed itself over to a program that started: the
/// run's end is that program's, before and after it was reaped, which a
/// stop takes its own path to ([`end_handed_over`]).
pub fn handed_over() -> bool {
    matches!(
        hand_over().stage,
        Stage::Running(_) | Stage::Killing(_) | Stage::Exited(_) | Stage::Reaped
    )
}

/// The program a bridged run handed itself over to while its pid is its
/// own (running, being killed, or exited and not yet reaped); 0 for none,
/// and once it was reaped.
pub fn handed_over_pid() -> i32 {
    match hand_over().stage {
        Stage::Running(pid) | Stage::Killing(pid) | Stage::Exited(pid) => pid,
        _ => 0,
    }
}

/// Set once the task's console printed its closing line (the `verdict`
/// slot, [`note_closing_line`]), which the `exit` message reports: a run that
/// ended without one (refused before its task started, or killed) leaves
/// the TUI to say how it ended.
static CLOSING_LINE: AtomicBool = AtomicBool::new(false);

/// Note that the task's console printed its closing line, which its
/// record, already ended, then keeps
/// ([`crate::engine::history::record_closing_line`]).
pub fn note_closing_line() {
    CLOSING_LINE.store(true, Ordering::SeqCst);
    crate::engine::history::record_closing_line();
}

/// Whether the task's console printed its closing line, as the `exit`
/// message and the run's record say it (`closing_line_printed`). None in a
/// process that is no bridged child.
pub fn closing_line_printed() -> Option<bool> {
    ACCEPTED.get()?;
    Some(CLOSING_LINE.load(Ordering::SeqCst))
}

/// The signal a stop is passed on to a program as: SIGTERM where the first
/// stop was a SIGTERM or a hangup
/// ([`crate::engine::cancellation::first_stop_signal`]), as the run itself
/// takes them, else SIGINT. Async-signal-safe: an atomic load
/// alone.
pub fn stop_signal() -> i32 {
    match crate::engine::cancellation::first_stop_signal() {
        libc::SIGTERM | libc::SIGHUP => libc::SIGTERM,
        _ => libc::SIGINT,
    }
}

/// The program a bridged run handed itself over to has exited, seen but
/// not yet reaped, so its pid is still its own: whether the run ends with
/// it (its code, or by its signal), rather than with a stop already
/// killing it ([`end_handed_over`]).
pub fn claim_program_exit() -> bool {
    let mut state = hand_over();
    match state.stage {
        Stage::Running(pid) => {
            state.stage = Stage::Exited(pid);
            true
        }
        _ => false,
    }
}

/// Whether the program a bridged run handed itself over to is still
/// running: there is one, and it has not exited.
pub fn handed_over_running() -> bool {
    matches!(hand_over().stage, Stage::Running(_))
}

/// Pass a stop on to the program a bridged run handed itself over to as
/// `signal`, once however many ask: the run starting it (a stop that came
/// before the spawn), the signal watch (one the program missed), the watch
/// that stops a run once its TUI is gone, and a forced exit before its
/// kill all may. One passed by the run just after the spawn (a stop that
/// came before it) lands on the program's first instructions, before any
/// handler of its own is set. The signal is followed by SIGCONT, as each of
/// a stop sequence's graceful signals is (`children::Stop::stop_process`),
/// so a program stopped by a SIGSTOP or SIGTSTP sent to it acts on it
/// rather than holding it until its kill. Whether this call passed it:
/// only to a program still running, under the state's lock ([`HAND_OVER`]).
#[cfg(unix)]
pub fn pass_stop_once(signal: i32) -> bool {
    let mut state = hand_over();
    if state.stop_passed_at.is_some() {
        return false;
    }
    state.stop_passed_at = Some(std::time::Instant::now());
    match state.stage {
        // SAFETY: signals to this process's own child, which cannot be
        // reaped while the lock is held (its exit is claimed under it
        // first).
        Stage::Running(pid) => unsafe {
            let passed = libc::kill(pid, signal) == 0;
            if passed {
                libc::kill(pid, libc::SIGCONT);
            }
            passed
        },
        _ => false,
    }
}

/// SIGCONT to the program a bridged run handed itself over to, while it
/// runs, under the state's lock ([`HAND_OVER`]), as [`pass_stop_once`]
/// follows a stop it passes on: for a stop the program got as its group's
/// (the TUI signals the run's group, as a terminal does), which is not
/// passed on, or for one passed on earlier. A program stopped by a SIGSTOP
/// or SIGTSTP sent to it then acts on that stop rather than holding it
/// until its kill. Nothing to a program that is not stopped, unless it
/// handles SIGCONT.
#[cfg(unix)]
pub fn resume_handed_over() {
    let state = hand_over();
    if let Stage::Running(pid) = state.stage {
        // SAFETY: a signal to this process's own child, which cannot be
        // reaped while the lock is held (its exit is claimed under it
        // first).
        unsafe { libc::kill(pid, libc::SIGCONT) };
    }
}

/// When a stop was passed on to the program a bridged run handed itself
/// over to, if one was ([`pass_stop_once`]): what the program's grace to
/// end on it is counted from.
pub fn stop_passed_at() -> Option<std::time::Instant> {
    hand_over().stop_passed_at
}

/// Whether a stop (a second, or one whose grace ran out) asked to end the
/// run after its handed-over program exited ([`Stage`]): the run then ends
/// without waiting further for what the program left (a grandchild
/// holding its pipes).
pub fn handed_over_end_asked() -> bool {
    hand_over().end_asked
}

/// End a bridged run whose handed-over program a stop has outlasted, with
/// `code`, and say so (`exiting with code N`): its record takes `code` as
/// a stopped run's ([`crate::engine::history::hand_over_ended`]), the TUI
/// is told the run ended so (`{"t": "exit"}`, [`finish_by`]), the
/// program's unended line goes to the output files (`process.rs`'s
/// `copy_held_lines`), and the process exits with `code`, the program
/// killed first. Where this process leads its own group (as a run the TUI
/// starts does), everything left in that group, the program's own children
/// among them, is killed as it exits ([`kill_group_after_exit`]). A run
/// that handed over to none ends with `code` all the same, nothing killed
/// but, where this process leads its group, that group as it exits; no
/// caller reaches that today, as each calls this only once a program was
/// handed over to.
///
/// A program that has exited (its exit seen by the waiting thread or not
/// yet) is not killed: the run ends with its own code, and this call waits
/// for that end, which it hurries ([`handed_over_end_asked`]). A call
/// while another is killing the program waits too. Never returns.
#[cfg(unix)]
pub fn end_handed_over(code: u8) -> ! {
    let pid = {
        let mut state = hand_over();
        match state.stage {
            Stage::Running(pid) if !bazel::process::signal::has_exited(pid as u32) => {
                state.stage = Stage::Killing(pid);
                pid
            }
            Stage::Running(_) | Stage::Exited(_) | Stage::Reaped => {
                state.end_asked = true;
                drop(state);
                park_until_exit();
            }
            Stage::Killing(_) => {
                drop(state);
                park_until_exit();
            }
            Stage::Idle | Stage::Starting | Stage::Closed => 0,
        }
    };
    // `Killing`: the waiting thread never reaps it, so its pid is its own.
    // Killed first, so what it writes stops before the end is sent.
    if pid > 0 {
        // SAFETY: a signal to this process's own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    crate::errln!("aspect-cli: exiting with code {code}");
    crate::engine::history::hand_over_ended(code, true);
    finish_by(
        Some(std::time::Instant::now() + END_BOUND),
        code,
        true,
        None,
    );
    crate::engine::std::process::copy_held_lines();
    crate::engine::temp_console::end();
    // SAFETY: getpgrp and getpid only read this process's ids.
    if unsafe { libc::getpgrp() == libc::getpid() } {
        kill_group_after_exit();
    }
    std::process::exit(i32::from(code));
}

/// SIGKILL to everything in this process's group once this process has
/// exited, so its own exit code stands: a forked helper in the group waits
/// for the end of a pipe only this process holds open, then kills the
/// group, itself included. The caller leads the group, so nothing outside
/// what it started is reached; but within it, a Bazel client the run
/// started in its group is killed too (its server, which leads its own
/// session, is not). Only a run the TUI starts arms it (a stop ending a
/// handed-over program, [`end_handed_over`], or closing a hand-over that
/// was starting, [`close_hand_over`]), and the TUI never runs on CI. Where
/// the helper cannot be made, the group is killed at once, this process
/// with it.
#[cfg(unix)]
fn kill_group_after_exit() {
    use std::os::fd::IntoRawFd;
    // `std::io::pipe` makes both ends close-on-exec: with `pipe2` on Linux,
    // with `pipe` and then `fcntl` on macOS, where a fork on another thread
    // in that instant could inherit the write end and hold the helper back
    // until that process exits (the bridge pipe's caveat, too).
    let Ok((read, write)) = std::io::pipe() else {
        // SAFETY: a signal to the group this process leads.
        unsafe { libc::kill(0, libc::SIGKILL) };
        return;
    };
    let (read, write) = (read.into_raw_fd(), write.into_raw_fd());
    // SAFETY: fork, close, read, kill and _exit are async-signal-safe, all
    // the helper calls after the fork; the signals go to the group this
    // process leads.
    unsafe {
        match libc::fork() {
            0 => {
                libc::close(write);
                let mut byte = 0u8;
                // Until this process exits (end of file) or the read fails
                // other than for a signal, never spinning on an error.
                while libc::read(read, (&raw mut byte).cast(), 1) < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                }
                libc::kill(0, libc::SIGKILL);
                libc::_exit(0);
            }
            -1 => {
                libc::kill(0, libc::SIGKILL);
            }
            _ => {
                // The write end stays open until this process exits.
                libc::close(read);
            }
        }
    }
}

/// Once the command a run hands itself over to (`Command.exec()`) has
/// started, as this process's child (`process.rs`'s `hand_over_bridged`):
/// the CLI's lines not yet sent go to the TUI, a line left unended ended,
/// as [`finish`] sends them at the end, and `{"t": "replaced"}` after
/// them, so the TUI knows the run handed over; an exec that cannot start
/// sends none, the task going on. The program's output follows as the
/// CLI's own lines ([`send_cli_lines_now`]), and the bridge's `exit` once it
/// ends ([`finish_by`], [`end_handed_over`]).
pub fn before_exec() {
    let Some(a) = ACCEPTED.get() else {
        return;
    };
    let mut pipe = a.pipe.lock().unwrap_or_else(|p| p.into_inner());
    let lines = {
        let mut log = a.log.lock().unwrap_or_else(|p| p.into_inner());
        if FINISHED.load(Ordering::SeqCst) {
            return;
        }
        let mut lines = drain_and_keep_cli_lines(a, &mut log, true);
        lines.extend(keep_line(
            a,
            &mut log,
            serde_json::json!({"t": "replaced"}),
            None,
        ));
        lines
    };
    let _ = pipe_lines(a, &mut pipe, &lines, GiveUp::WhenBounded);
}

/// Whether the run was stopped as its root token records it (a SIGINT,
/// SIGTERM or hangup), once the watcher has recorded a stop the signal
/// handler noted ([`crate::engine::cancellation::settle_noted_stop`]).
fn root_cancelled() -> bool {
    let signals = crate::engine::cancellation::Signals::global();
    crate::engine::cancellation::settle_noted_stop(signals);
    signals.root().is_cancelled()
}

/// The bridge's last message: `{"t": "exit", "code": N, "cancelled": B,
/// "closing_line_printed": C}`, `code` the process's exit code,
/// `cancelled` whether its run was stopped and `closing_line_printed`
/// whether its console printed the task's closing line
/// ([`note_closing_line`]).
fn exit_message(code: u8, cancelled: bool) -> serde_json::Value {
    let printed = closing_line_printed().unwrap_or(false);
    serde_json::json!({"t": "exit", "code": code, "cancelled": cancelled, "closing_line_printed": printed})
}

/// Tell the TUI that this bridged child's task `id` started: `{"t":
/// "task", "id": id}`, then its echo, `{"t": "echo", "cwd", "argv",
/// "typed_argv"}` (the folder it runs in and its command line as the
/// history keeps it, and as typed where the TUI's variables gave it
/// values), sent by the runtime as the task starts, before any pre-task
/// or idle hook runs: the `task` message's `ms` is the start its run's
/// times count from. Nothing in a process that is no bridged child.
pub fn send_task_start(id: &str, argv: Vec<String>, typed_argv: Vec<String>) {
    if ACCEPTED.get().is_none() {
        return;
    }
    let _ = send(serde_json::json!({"t": "task", "id": id}));
    let cwd = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ =
        send(serde_json::json!({"t": "echo", "cwd": cwd, "argv": argv, "typed_argv": typed_argv}));
}

/// Send `{"t": "terminal"}` and end the bridge: the task this child was
/// asked to run needs the terminal, which the TUI gives it instead.
pub fn refuse_for_terminal() {
    let _ = send(serde_json::json!({"t": "terminal"}));
    FINISHED.store(true, Ordering::SeqCst);
}

/// `ctx.std.bridge`: the bridge to the TUI that started this run.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.Bridge>")]
pub struct Bridge;

starlark_simple_value!(Bridge);

#[starlark_value(type = "std.Bridge")]
impl<'v> values::StarlarkValue<'v> for Bridge {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("bridge_methods", bridge_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn bridge_methods(registry: &mut MethodsBuilder) {
    /// Send `message` to the TUI: JSON-encoded as one line, written whole
    /// (waiting while the TUI is behind), and kept in the run's history
    /// entry (`ui.jsonl`). Once the TUI stopped reading it goes only there.
    /// The runtime sets its `ms` (and the first message's `epoch_ms`):
    /// when it was sent, on the one clock every message is timed by.
    fn send<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] message: Value<'v>,
    ) -> anyhow::Result<NoneType> {
        this.downcast_ref_err::<Bridge>().into_anyhow_result()?;
        if message.get_type() != "dict" {
            anyhow::bail!("send() takes a dict, got '{}'", message.get_type());
        }
        send(message.to_json_value()?)?;
        Ok(NoneType)
    }

    /// The lines the CLI wrote since the last call (its console's, `print()`,
    /// diagnostics, the task's own `ctx.std.io` writes and its children's
    /// output), each `[line, links, coloured, seq, ms]`: `line` with its
    /// escape sequences stripped, `links` its OSC 8 links as `[start, end,
    /// url]` by character, `coloured` the same text with its colour kept,
    /// `seq` its place in the order lines arrived, counted with
    /// `output_feed()`'s `seqs`, and `ms` when it ended, in the `ms` of the
    /// bridge's messages. A line past 64 KiB is cut as it is written,
    /// ending short of any part of the task's secret values the cut split,
    /// and ends with `…`.
    /// What is left at the end goes to the TUI by itself.
    ///
    /// With `max_chars`, a line whose entry alone would take more than that
    /// as JSON is cut to fit, `…` where it was cut, its links dropped and its
    /// coloured form the cut text, and redacted of the task's secret values
    /// before the cut, as a cut could split one where `ui.jsonl`'s redaction
    /// would no longer find it.
    fn cli_lines<'v>(
        this: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] max_chars: NoneOr<i32>,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        this.downcast_ref_err::<Bridge>().into_anyhow_result()?;
        let secrets = crate::out::secrets();
        let mut lines = cli_lines(false, &secrets);
        if let NoneOr::Other(max) = max_chars {
            let room = usize::try_from(max)
                .ok()
                .filter(|&m| m > 0)
                .ok_or_else(|| {
                    anyhow::anyhow!("cli_lines(): max_chars must be above 0, got {max}")
                })?;
            for line in &mut lines {
                fit_line(line, room, &secrets);
            }
        }
        Ok(heap.alloc(serde_json::Value::Array(lines)))
    }

    /// `text` redacted of the run's secret values, as its output files and
    /// `ui.jsonl` redact them (`<REDACTED>`, a secret a colour change
    /// splits found too, a `<REDACTED>` already there left whole): for a
    /// line about to be cut, as a cut could split one where `ui.jsonl`'s
    /// redaction would no longer find it. The secrets are the runtime's one
    /// set ([`crate::out::secrets`]): its typed variables' values from the
    /// CLI's start, its secret flags' once its flags are read, whether or
    /// not the run keeps a history entry.
    fn redact<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] text: &str,
    ) -> anyhow::Result<String> {
        this.downcast_ref_err::<Bridge>().into_anyhow_result()?;
        Ok(crate::out::redact_shown(text, &crate::out::secrets()).into_owned())
    }

    /// How many of the CLI's lines were let go since the last call, unsent:
    /// past the 10,000 a drain keeps, when `cli_lines()` is called too
    /// seldom. Counted from 0 again after each call.
    fn cli_dropped<'v>(this: Value<'v>) -> anyhow::Result<u64> {
        this.downcast_ref_err::<Bridge>().into_anyhow_result()?;
        Ok(CLI_DROPPED.swap(0, Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    /// A run folder is heeded only where this user made it as
    /// `make_run_dir` makes one: named so, a folder and no link, closed to
    /// everyone else.
    #[test]
    fn a_run_folder_is_heeded_only_as_made() {
        use std::os::unix::fs::PermissionsExt;
        let of = |dir: &Path| run_dir_of(&offer_value(42, 80, 24, Some(dir), None));
        let made = make_run_dir().expect("a run folder");
        assert!(
            made.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(RUN_DIR_PREFIX)
        );
        assert_eq!(
            std::fs::metadata(&made).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(of(&made), Some(made.clone()));
        assert_eq!(run_dir_of(&offer_value(42, 80, 24, None, None)), None);

        let scratch = tempfile::tempdir().unwrap();
        let other = scratch.path().join("elsewhere");
        std::fs::create_dir(&other).unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(of(&other), None, "not named as one");
        let open = scratch.path().join(format!("{RUN_DIR_PREFIX}open"));
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(of(&open), None, "open to others");
        let link = scratch.path().join(format!("{RUN_DIR_PREFIX}link"));
        std::os::unix::fs::symlink(&made, &link).unwrap();
        assert_eq!(of(&link), None, "a link");
        assert_eq!(of(Path::new("aspect-tui-relative")), None, "relative");
        std::fs::remove_dir_all(&made).unwrap();
    }

    /// The screen size written to a run folder reads back whole; none, or
    /// one with a side of 0, reads as none.
    #[test]
    fn a_screen_size_reads_back_as_written() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_screen_size(dir.path()), None);
        write_screen_size(dir.path(), 132, 40).unwrap();
        assert_eq!(read_screen_size(dir.path()), Some((132, 40)));
        write_screen_size(dir.path(), 90, 20).unwrap();
        assert_eq!(read_screen_size(dir.path()), Some((90, 20)));
        assert!(!dir.path().join(format!("{SCREEN_SIZE_FILE}.tmp")).exists());
        std::fs::write(
            dir.path().join(SCREEN_SIZE_FILE),
            r#"{"cols": 0, "rows": 20}"#,
        )
        .unwrap();
        assert_eq!(read_screen_size(dir.path()), None);
    }

    #[test]
    fn an_offer_parses_only_whole() {
        assert_eq!(
            parse(r#"{"pid": 42, "fd": 3, "cols": 120, "rows": 40}"#),
            Some(Offer {
                pid: 42,
                fd: 3,
                cols: 120,
                rows: 40,
                bg: None,
            })
        );
        for bg in [
            None,
            Some(aspect_theme::Appearance::Light),
            Some(aspect_theme::Appearance::Dark),
        ] {
            assert_eq!(
                parse(&offer_value(42, 120, 40, None, bg)),
                Some(Offer {
                    pid: 42,
                    fd: 3,
                    cols: 120,
                    rows: 40,
                    bg,
                })
            );
        }
        assert_eq!(
            parse(r#"{"pid": 42, "fd": 3, "cols": 120, "rows": 40, "bg": "any"}"#).map(|o| o.bg),
            Some(None),
            "a background that is neither light nor dark is none"
        );
        for bad in [
            "",
            "{",
            "42",
            r#"{"pid": 42, "fd": 3, "cols": 120}"#,
            r#"{"pid": "42", "fd": 3, "cols": 120, "rows": 40}"#,
            r#"{"pid": 1, "fd": 3, "cols": 120, "rows": 40}"#,
            r#"{"pid": 42, "fd": -1, "cols": 120, "rows": 40}"#,
            r#"{"pid": 42, "fd": 0, "cols": 120, "rows": 40}"#,
            r#"{"pid": 42, "fd": 1, "cols": 120, "rows": 40}"#,
            r#"{"pid": 42, "fd": 2, "cols": 120, "rows": 40}"#,
            r#"{"pid": 42, "fd": 4, "cols": 120, "rows": 40}"#,
            r#"{"pid": 42, "fd": 3, "cols": 0, "rows": 40}"#,
            r#"{"pid": 42, "fd": 3, "cols": 70000, "rows": 40}"#,
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    /// Heeded from the parent alone, on an open descriptor; a gone process
    /// that is not the parent means the run's the TUI went first.
    #[test]
    fn an_offer_is_heeded_from_the_parent_on_an_open_descriptor() {
        let offer = |pid: i32| format!(r#"{{"pid": {pid}, "fd": 3, "cols": 80, "rows": 24}}"#);
        let open = |_| true;
        let closed = |_| false;
        let alive = |_| false;
        let gone = |_| true;
        assert!(matches!(
            judge(Some(&offer(7)), 7, open, alive),
            Verdict::Accepted(Offer { pid: 7, .. })
        ));
        assert_eq!(judge(Some(&offer(7)), 7, closed, alive), Verdict::Plain);
        assert_eq!(judge(Some(&offer(7)), 8, open, alive), Verdict::Plain);
        assert_eq!(judge(Some(&offer(7)), 8, open, gone), Verdict::ParentGone);
        assert_eq!(judge(Some("{not json"), 7, open, gone), Verdict::Plain);
        assert_eq!(judge(None, 7, open, gone), Verdict::Plain);
    }

    /// What `ui.jsonl` keeps of a message is redacted of the secrets in
    /// every field but the protocol's, a coloured line's too, a tip's `key`
    /// and a field a kind gains later included, and the keys of a task's
    /// own maps; a message with none, or a run with no secrets, is kept as
    /// sent.
    #[test]
    fn a_message_is_kept_redacted_of_secrets() {
        let secrets = vec!["s3cr3t".to_string()];
        let message = serde_json::json!({
            "t": "frame",
            "lines": ["token s3cr3t", 7],
            "cli": [["s3cr3t", [], "\u{1b}[1ms3c\u{1b}[0mr3t", 1]],
            "kinds": ["s3cr3t"],
        });
        assert_eq!(
            super::redacted(&message, &secrets),
            Some(serde_json::json!({
                "t": "frame",
                "lines": ["token <REDACTED>", 7],
                "cli": [["<REDACTED>", [], "\u{1b}[1m<REDACTED>\u{1b}[0m", 1]],
                "kinds": ["s3cr3t"],
            }))
        );
        let update = serde_json::json!({"t": "update", "data": {"s3cr3t": {"s3cr3t": "s3cr3t"}}});
        assert_eq!(
            super::redacted(&update, &secrets),
            Some(
                serde_json::json!({"t": "update", "data": {"s3cr3t": {"<REDACTED>": "<REDACTED>"}}})
            )
        );
        let tips = serde_json::json!({"t": "tips", "tips": [{"id": "s3cr3t", "severity": "s3cr3t", "title": "s3cr3t", "key": "s3cr3t", "_agg_base": {"s3cr3t": ["s3cr3t"]}, "vars": {"s3cr3t": "s3cr3t"}}]});
        assert_eq!(
            super::redacted(&tips, &secrets),
            Some(
                serde_json::json!({"t": "tips", "tips": [{"id": "s3cr3t", "severity": "s3cr3t", "title": "<REDACTED>", "key": "<REDACTED>", "_agg_base": {"<REDACTED>": ["<REDACTED>"]}, "vars": {"<REDACTED>": "<REDACTED>"}}]})
            )
        );
        // The execution log's counts: its own keys and its kinds kept, the
        // runners and paths under the rest redacted; an action's kind kept.
        let spawns = serde_json::json!({"t": "spawns", "delta": {"spawns": 1, "log_kinds": {"disk": 1}, "runners": {"s3cr3t-sandbox": 1}, "log_runners": {"out/s3cr3t/test.log": {"remote": 1}}}, "actions": {"out/s3cr3t/a.o": "disk"}});
        assert_eq!(
            super::redacted(
                &spawns,
                &[
                    "s3cr3t".to_string(),
                    "disk".to_string(),
                    "remote".to_string()
                ]
            ),
            Some(
                serde_json::json!({"t": "spawns", "delta": {"spawns": 1, "log_kinds": {"disk": 1}, "runners": {"<REDACTED>-sandbox": 1}, "log_runners": {"out/<REDACTED>/test.log": {"<REDACTED>": 1}}}, "actions": {"out/<REDACTED>/a.o": "disk"}})
            )
        );
        // Another kind's `actions` is redacted whole.
        let other = serde_json::json!({"t": "frame", "actions": {"a": "s3cr3t"}});
        assert_eq!(
            super::redacted(&other, &["s3cr3t".to_string()]),
            Some(serde_json::json!({"t": "frame", "actions": {"a": "<REDACTED>"}}))
        );
        // A field a known kind gains later is redacted, not passed through.
        let extra = serde_json::json!({"t": "frame", "kinds": ["s3cr3t"], "said": "s3cr3t"});
        assert_eq!(
            super::redacted(&extra, &secrets),
            Some(serde_json::json!({"t": "frame", "kinds": ["s3cr3t"], "said": "<REDACTED>"}))
        );
        assert_eq!(
            super::redacted(&serde_json::json!({"t": "cli"}), &secrets),
            None
        );
        assert_eq!(super::redacted(&message, &[]), None);
    }

    /// A secret that is one of the protocol's words (`exit`, `lines`,
    /// `build`) changes no message's kind, key or verb: only the text that
    /// holds it.
    #[test]
    fn a_secret_that_is_a_protocol_word_changes_no_message() {
        let secrets: Vec<String> = ["exit", "lines", "build"].map(String::from).to_vec();
        for message in [
            serde_json::json!({"t": "exit", "code": 0, "cancelled": false}),
            serde_json::json!({"t": "build", "verb": "build"}),
            serde_json::json!({"t": "cli", "lines": []}),
        ] {
            assert_eq!(super::redacted(&message, &secrets), None, "{message}");
        }
        assert_eq!(
            super::redacted(
                &serde_json::json!({"t": "cli", "lines": [["build lines", [], "build", 1]]}),
                &secrets
            ),
            Some(
                serde_json::json!({"t": "cli", "lines": [["<REDACTED> <REDACTED>", [], "<REDACTED>", 1]]})
            )
        );
    }

    /// A burst goes as several messages, each within the cap, in order,
    /// each line's time in its message's runs (`times`), the line itself
    /// as the wire has it; a line too long for one is cut, its links and
    /// colour dropped; what was dropped (let go before them) rides on the
    /// first; nothing at all sends nothing.
    #[test]
    fn cli_lines_go_as_messages_within_the_cap() {
        let line = |text: &str, seq: u64| {
            serde_json::json!([
                text,
                [[0, 1, "https://x"]],
                format!("\x1b[31m{text}"),
                seq,
                100 * (seq / 3)
            ])
        };
        let lines: Vec<_> = (0..10).map(|i| line(&"x".repeat(30), i)).collect();
        let cap = 200;
        let messages = cli_messages(lines, 0, cap, &[]);
        assert!(messages.len() > 1, "{messages:?}");
        let mut seqs = vec![];
        let mut times = vec![];
        for m in &messages {
            assert_eq!(m["t"], "cli");
            assert!(m.get("dropped").is_none());
            let taken = m["lines"].as_array().unwrap();
            assert!(taken.iter().map(json_len).sum::<usize>() <= cap, "{m}");
            assert!(
                taken.iter().all(|l| l.as_array().unwrap().len() == 4),
                "{m}"
            );
            seqs.extend(taken.iter().map(|l| l[3].as_u64().unwrap()));
            let runs = m["times"].as_array().unwrap();
            for w in runs.windows(2) {
                assert_ne!(w[0][0], w[1][0], "a run is one pair: {m}");
            }
            for run in runs {
                times.extend(std::iter::repeat_n(
                    run[0].as_u64().unwrap(),
                    run[1].as_u64().unwrap() as usize,
                ));
            }
        }
        assert_eq!(seqs, (0..10).collect::<Vec<_>>());
        assert_eq!(times, (0..10).map(|s| 100 * (s / 3)).collect::<Vec<_>>());
        let messages = cli_messages(
            (0..10).map(|i| line(&"x".repeat(30), i)).collect(),
            4,
            cap,
            &[],
        );
        let dropped: Vec<_> = messages.iter().map(|m| m.get("dropped").cloned()).collect();
        assert_eq!(dropped[0], Some(serde_json::json!(4)), "{messages:?}");
        assert!(dropped[1..].iter().all(Option::is_none), "{messages:?}");

        let messages = cli_messages(vec![line(&"é".repeat(500), 7)], 3, cap, &[]);
        assert_eq!(messages.len(), 1);
        let cut = &messages[0]["lines"][0];
        assert!(json_len(cut) <= cap, "{cut}");
        assert!(cut[0].as_str().unwrap().ends_with('…'));
        assert_eq!(cut[1], serde_json::json!([]));
        assert_eq!(cut[2], cut[0]);
        assert_eq!(cut[3], 7);
        assert_eq!(messages[0]["dropped"], 3);

        assert_eq!(
            cli_messages(vec![], 2, cap, &[]),
            vec![serde_json::json!({"t": "cli", "lines": [], "times": [], "dropped": 2})]
        );
        assert!(cli_messages(vec![], 0, cap, &[]).is_empty());
    }

    /// A line cut to fit is redacted whole first: a secret the cut lands
    /// inside leaves no part of it behind, in the line or its coloured form.
    #[test]
    fn a_line_is_redacted_before_it_is_cut() {
        let secret = "SECRETVALUE1234";
        let secrets = vec![secret.to_string()];
        let text = format!("{}{secret}{}", "x".repeat(20), "y".repeat(200));
        for room in [8 * 22, 8 * 25, 8 * 30] {
            let mut entry = serde_json::json!([text, [], format!("\x1b[1m{text}"), 1]);
            fit_line(&mut entry, room, &secrets);
            for part in [&entry[0], &entry[2]] {
                let cut = part.as_str().unwrap();
                assert!(cut.ends_with('…'), "{cut}");
                assert!(!cut.contains("SECR"), "room {room}: {cut}");
            }
        }
        let mut short = serde_json::json!([secret, [], secret, 1]);
        fit_line(&mut short, 1 << 10, &secrets);
        assert_eq!(
            short[0], secret,
            "a line that fits is left to ui.jsonl's redaction"
        );
    }

    /// A message log, for what it keeps in `ui.jsonl`.
    fn log() -> MessageLog {
        MessageLog::new()
    }

    /// The messages `path`, a `ui.jsonl`, holds.
    fn kept(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// What is sent before the history entry is known is held, and written
    /// first, redacted of the run's secrets as known then, once `ui.jsonl`
    /// opens.
    #[test]
    fn messages_before_the_entry_reach_ui_jsonl_once_it_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_LOG);
        let mut log = log();
        log.keep(&serde_json::json!({"t": "view"}));
        log.keep(
            &serde_json::json!({"t": "cli", "lines": [["hEldS3cretVal", [], "hEldS3cretVal", 1]]}),
        );
        assert!(!path.exists());
        // A secret noted after the message was held: redacted as it is written.
        crate::out::add_secrets(["hEldS3cretVal".to_owned()]);
        log.open_ui_at(&path);
        log.keep(&serde_json::json!({"t": "task", "id": "x"}));
        assert_eq!(
            kept(&path),
            vec![
                serde_json::json!({"t": "view"}),
                serde_json::json!({"t": "cli", "lines": [["<REDACTED>", [], "<REDACTED>", 1]]}),
                serde_json::json!({"t": "task", "id": "x"}),
            ]
        );
    }

    /// A `ui.jsonl` that cannot be opened is not tried again, and nothing
    /// more is held for it, what was held let go.
    #[test]
    fn a_ui_jsonl_that_cannot_open_holds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone").join(UI_LOG);
        let mut log = log();
        log.keep(&serde_json::json!({"t": "view"}));
        log.open_ui_at(&path);
        assert!(log.ui_failed && log.early.is_empty());
        log.keep(&serde_json::json!({"t": "task", "id": "x"}));
        log.keep(&serde_json::json!({"t": "exit", "code": 0}));
        assert!(log.early.is_empty() && log.ui.is_none());
    }

    /// `ui.jsonl` stops at its cap with one `cut` line, its head kept and
    /// the run's `exit` still written after it.
    #[test]
    fn ui_jsonl_stops_at_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_LOG);
        let mut log = log();
        log.open_ui_at(&path);
        log.ui.as_mut().unwrap().cap = 200;
        log.keep(&serde_json::json!({"t": "task", "id": "x"}));
        for i in 0..20 {
            log.keep(&serde_json::json!({"t": "cli", "lines": [[format!("line {i}"), [], "", i]]}));
        }
        log.keep(&serde_json::json!({"t": "exit", "code": 0}));
        let got = kept(&path);
        let size = std::fs::metadata(&path).unwrap().len();
        let types: Vec<&str> = got.iter().map(|m| m["t"].as_str().unwrap()).collect();
        assert_eq!(types[0], "task");
        assert_eq!(&types[types.len() - 2..], ["cut", "exit"], "{types:?}");
        assert_eq!(types.iter().filter(|t| **t == "cut").count(), 1);
        assert_eq!(got[got.len() - 2]["max_bytes"], 200);
        assert!(size < 400, "{size}");
    }

    /// Past [`MAX_EARLY_UI`] before the entry is known, no message more is
    /// held, even one that would fit, and `ui.jsonl` gets what was held, a
    /// `cut` line naming that cap, and then only the `exit`.
    #[test]
    fn messages_past_the_early_cap_are_cut_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_LOG);
        let mut log = log();
        log.keep(&serde_json::json!({"t": "view"}));
        let big = "x".repeat(MAX_EARLY_UI);
        log.keep(&serde_json::json!({"t": "cli", "lines": [[big, [], "", 1]]}));
        log.keep(&serde_json::json!({"t": "task", "id": "late"}));
        log.keep(&serde_json::json!({"t": "exit", "code": 0}));
        log.open_ui_at(&path);
        log.keep(&serde_json::json!({"t": "task", "id": "after"}));
        assert_eq!(
            kept(&path),
            vec![
                serde_json::json!({"t": "view"}),
                serde_json::json!({"t": "cut", "max_bytes": MAX_EARLY_UI}),
                serde_json::json!({"t": "exit", "code": 0}),
            ]
        );
    }

    /// Every message is stamped with `ms` on the log's one clock, never
    /// going back, a stamp the sender set replaced; the first, the `task`
    /// and the `exit` carry `epoch_ms`, the wall clock as each was sent.
    #[test]
    fn messages_are_stamped_on_one_clock() {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut log = log();
        let started = std::time::Instant::now();
        let mut first = serde_json::json!({"t": "view", "ms": 999999});
        let mut second = serde_json::json!({"t": "cli", "lines": []});
        let mut task = serde_json::json!({"t": "task", "id": "x"});
        let mut exit = serde_json::json!({"t": "exit", "code": 0});
        log.stamp(&mut first, started, None);
        std::thread::sleep(std::time::Duration::from_millis(5));
        log.stamp(&mut second, started, None);
        log.stamp(&mut task, started, None);
        log.stamp(&mut exit, started, None);
        let (a, b) = (
            first["ms"].as_u64().unwrap(),
            second["ms"].as_u64().unwrap(),
        );
        assert!(a < 999999 && b >= a + 5, "{a} {b}");
        let epoch = first["epoch_ms"].as_u64().unwrap();
        assert!(
            epoch + 1000 >= before && epoch <= before + 1000,
            "{epoch} {before}"
        );
        assert!(second.get("epoch_ms").is_none());
        for later in [&task, &exit] {
            let at = later["epoch_ms"].as_u64().unwrap() - later["ms"].as_u64().unwrap();
            let start = epoch - a;
            assert!(at.abs_diff(start) <= 2, "one clock: {at} {start}");
        }
    }

    /// `ui.jsonl` is made the owner's alone, whatever the umask allows.
    #[test]
    fn the_ui_log_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_LOG);
        open_ui_log(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// A descriptor another test thread could reuse is never looked at
    /// closed: one far past any this process opens stands for that.
    #[test]
    fn an_open_descriptor_is_told_from_a_closed_one() {
        let (_read, write) = std::io::pipe().unwrap();
        assert!(fd_open(write.as_raw_fd()));
        assert!(!fd_open(1 << 20));
        assert!(!fd_open(-1));
    }

    /// How a program that exits 7 on SIGINT ends once handed over to,
    /// stopped (SIGSTOP), and then asked to stop as `stop` asks: within five
    /// seconds, or None. The one hand-over state ([`HAND_OVER`]) is the
    /// test's for its length ([`crate::test::hand_over_lock`]), and put back
    /// idle.
    fn how_a_stopped_handed_over_program_ends(
        stop: impl FnOnce(i32),
    ) -> Option<std::process::ExitStatus> {
        let _one = crate::test::hand_over_lock();
        crate::test::default_sigint();
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("trap 'exit 7' INT; : > \"$READY\"; while :; do sleep 0.05; done")
            .env("READY", &ready)
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let guard = crate::test::KillOnDrop::new(child.id());
        crate::test::wait_for_file(&ready);
        guard.stop();
        struct ResetHandOver;
        impl Drop for ResetHandOver {
            fn drop(&mut self) {
                *hand_over() = HandOver {
                    stage: Stage::Idle,
                    end_asked: false,
                    stop_passed_at: None,
                };
            }
        }
        let reset = ResetHandOver;
        let pid = child.id() as i32;
        assert!(handed_over_to(pid), "handed over");
        stop(pid);
        drop(reset);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                guard.mark_reaped();
                return Some(status);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        guard.mark_reaped();
        None
    }

    /// A program stopped by a SIGSTOP or SIGTSTP sent to it holds a SIGINT
    /// it traps until it is continued: the stop passed on to it is followed
    /// by SIGCONT, so it exits on its trap rather than by its kill once the
    /// grace runs out.
    #[test]
    fn a_stopped_handed_over_program_acts_on_the_stop_passed_to_it() {
        let status = how_a_stopped_handed_over_program_ends(|_| {
            assert!(pass_stop_once(libc::SIGINT), "the stop was passed on");
        });
        assert_eq!(status.and_then(|s| s.code()), Some(7), "{status:?}");
    }

    /// A stopped program that got the stop as its group's, which is not
    /// passed on, acts on it once continued ([`resume_handed_over`]).
    #[test]
    fn a_stopped_handed_over_program_acts_on_its_groups_stop() {
        let status = how_a_stopped_handed_over_program_ends(|pid| {
            // SAFETY: a signal to this test's own child, as its group's.
            unsafe { libc::kill(pid, libc::SIGINT) };
            resume_handed_over();
        });
        assert_eq!(status.and_then(|s| s.code()), Some(7), "{status:?}");
    }
}
