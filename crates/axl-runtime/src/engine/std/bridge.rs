//! The bridge: how a child aspect-cli reports to the TUI, the full screen
//! that started it (`std.process.Command.bridge()`), on a descriptor of its
//! own, never on its stdout.
//!
//! The parent makes a pipe, puts its write end on the child's fd [`FD`] and
//! names it in [`VAR`] (`{"pid": <parent>, "fd": 3, "cols": C, "rows": R}`).
//! The child (`main`, before any thread exists) takes the variable out of
//! its environment and judges it ([`judge`]): heeded only when `pid` is its
//! parent and the descriptor is open. Accepted ([`accept`]), the descriptor
//! is closed on exec, so nothing the child runs inherits it, and the CLI's
//! own output (its lines, `print()`, diagnostics, the AXL streams, its
//! children's output passed on) goes into a feed ([`route`]) rather than to
//! fds 1 and 2, still copied to the run's output files. The task's AXL sees
//! the bridge as `ctx.std.bridge` ([`Bridge`]): `send()` writes a message,
//! one JSON object a line, to the descriptor, and to `ui.jsonl` in the
//! run's history entry; `cli_lines()` drains the feed and `cli_dropped()`
//! counts what it let go. At the process's end [`finish`] sends what is
//! left of the feed (`{"t": "cli", "lines": ...}`, split to stay under
//! [`MAX_MESSAGE_BYTES`] each) and then `{"t": "exit", "code": N,
//! "cancelled": B}`.
//!
//! A child the CLI starts for the TUI before it knows the TUI will open
//! (`process::prespawn_bridged`) is offered a second descriptor too,
//! [`GO_FD`] (`"go": 4`): it starts up as any bridged child, then waits
//! there ([`await_go`]) before it runs its task or writes a record, and
//! runs nothing when the pipe ends without [`GO`]. Its offer is accepted
//! or it exits at once ([`Verdict::Unwanted`]): it never runs plainly, and
//! never writes a record its parent did not ask for.
//!
//! Writes are whole lines under one process-wide lock, and block while the
//! pipe is full: a slow parent pauses the child, never kills it. Once the
//! reader is gone a write's `EPIPE` is ignored, and nothing more is sent.

use std::fs::File;
use std::io::Write;
use std::os::fd::{FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use allocative::Allocative;
use bazel::console::feed::{Feed, Source};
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

/// The descriptor a child started ahead of need ([`Offer::go`]) waits on
/// for its go-ahead.
pub const GO_FD: RawFd = 4;

/// What a parent writes on [`GO_FD`] to have a child it started ahead of
/// need run its task.
pub const GO: &[u8] = b"go\n";

/// The file in a run's history entry that keeps every message it sent.
pub const UI_LOG: &str = "ui.jsonl";

/// What [`VAR`] says: who started this process, where to write, the size
/// of the screen it shows this run in, and, for a child started ahead of
/// need, where it waits for its go-ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offer {
    pub pid: i32,
    pub fd: RawFd,
    pub cols: u16,
    pub rows: u16,
    /// [`GO_FD`], for a child started before its parent knew it would show
    /// the run: it runs its task only once [`GO`] arrives there
    /// ([`await_go`]), and nothing at all when the pipe ends first.
    pub go: Option<RawFd>,
}

/// [`VAR`]'s value for a child of `pid`, the bridge on [`FD`], a screen of
/// `cols` by `rows`, with `go` waiting on [`GO_FD`], and `dir` its run
/// folder ([`make_run_dir`]).
pub fn offer_value(pid: u32, cols: u16, rows: u16, go: bool, dir: Option<&Path>) -> String {
    let mut offer = serde_json::json!({"pid": pid, "fd": FD, "cols": cols, "rows": rows});
    if go {
        offer["go"] = GO_FD.into();
    }
    if let Some(dir) = dir.and_then(Path::to_str) {
        offer["dir"] = dir.into();
    }
    offer.to_string()
}

/// What every run folder's name starts with ([`make_run_dir`]), which
/// `aspect gc` sweeps once stale.
pub const RUN_DIR_PREFIX: &str = "aspect-tui-";

/// A run folder for a bridged child this process is about to start: a
/// private folder in the temp dir (`aspect-tui-<random>`, the owner's
/// alone), named in the child's offer, where a run that keeps no history
/// writes what this process follows (its builds' events: [`run_dir`]).
/// The parent removes it once it has read the run. None where none could
/// be made: such a run has no events to follow, as before.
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

/// [`VAR`]'s value as an [`Offer`], when it is the JSON object it should
/// be: `pid` above 1, `fd` exactly [`FD`] (never a standard stream), `cols`
/// and `rows` above 0, and `go`, when given, exactly [`GO_FD`].
pub fn parse(value: &str) -> Option<Offer> {
    let json: serde_json::Value = serde_json::from_str(value).ok()?;
    let int = |key: &str| json.get(key)?.as_i64();
    let go = match json.get("go") {
        None => None,
        Some(go) => Some(go.as_i64().filter(|&g| g == i64::from(GO_FD))? as RawFd),
    };
    let offer = Offer {
        pid: i32::try_from(int("pid")?).ok().filter(|&p| p > 1)?,
        fd: i32::try_from(int("fd")?).ok().filter(|&fd| fd == FD)?,
        cols: u16::try_from(int("cols")?).ok().filter(|&c| c > 0)?,
        rows: u16::try_from(int("rows")?).ok().filter(|&r| r > 0)?,
        go,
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
    /// An offer carrying [`Offer::go`] that is not accepted: a child started
    /// ahead of need whose parent is gone (or left it no descriptor), which
    /// nobody will take. It exits at once, silently, writing no record.
    Unwanted,
    /// No offer, or none to heed: an ordinary run.
    Plain,
}

/// Judge [`VAR`]'s `value`, for a process whose parent is `parent`:
/// accepted when it parses, names `parent`, and its descriptors are open
/// (`fd_open`); otherwise unwanted when it carries `go`, whatever `gone`
/// says (a parent that just died may still be a zombie); when it names
/// another process that is `gone`, the run's the TUI went before it began;
/// else it is not heeded.
pub fn judge(
    value: Option<&str>,
    parent: i32,
    fd_open: impl Fn(RawFd) -> bool,
    gone: impl Fn(i32) -> bool,
) -> Verdict {
    let Some(offer) = value.and_then(parse) else {
        return Verdict::Plain;
    };
    if offer.pid == parent && fd_open(offer.fd) && offer.go.is_none_or(&fd_open) {
        return Verdict::Accepted(offer);
    }
    if offer.go.is_some() {
        return Verdict::Unwanted;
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
    writer: Mutex<Writer>,
    /// The CLI's own output, for `cli_lines()` and [`finish`].
    feed: Arc<Feed>,
    /// Where [`await_go`] reads the go-ahead, until it has.
    go: Mutex<Option<File>>,
}

/// The bridge's write end and the run's `ui.jsonl`.
struct Writer {
    out: File,
    /// The reader went (`EPIPE`): nothing more is written to `out`.
    gone: bool,
    /// The run's `ui.jsonl`, once its history entry is known.
    ui: Option<File>,
}

static ACCEPTED: OnceLock<Accepted> = OnceLock::new();

/// Set once [`finish`] has sent the end: the CLI's output goes to fds 1
/// and 2 again, and nothing more is sent.
static FINISHED: AtomicBool = AtomicBool::new(false);

/// Become `offer`'s bridged child: its descriptor closed on exec, so no
/// process this one starts inherits it, and the CLI's own output routed into
/// the bridge's feed from now on ([`route`]). Once; a second offer is
/// ignored.
pub fn accept(offer: Offer) {
    for fd in std::iter::once(offer.fd).chain(offer.go) {
        // SAFETY: setting the close-on-exec flag of a descriptor this
        // process was handed for its own use.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    // SAFETY: the descriptors are open ([`judge`]) and are this process's
    // to own from now on.
    let (out, go) = unsafe {
        (
            File::from_raw_fd(offer.fd),
            offer.go.map(|fd| File::from_raw_fd(fd)),
        )
    };
    let _ = ACCEPTED.set(Accepted {
        offer,
        writer: Mutex::new(Writer {
            out,
            gone: false,
            ui: None,
        }),
        feed: Arc::new(Feed::default()),
        go: Mutex::new(go),
    });
}

/// For a child started ahead of need ([`Offer::go`]): wait for its parent's
/// go-ahead ([`GO`]) before running its task, and whether it came. The
/// pipe ending first (the parent closed it, chose not to show the run, or
/// is gone) means the run is not wanted: nothing of it runs and no record
/// is written. True at once for any other process.
pub fn await_go() -> bool {
    let Some(a) = ACCEPTED.get() else {
        return true;
    };
    let Some(mut go) = a.go.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return true;
    };
    let mut got = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match std::io::Read::read(&mut go, &mut byte) {
            Ok(1) => {
                got.push(byte[0]);
                if byte[0] == b'\n' {
                    return got == GO;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return false,
        }
    }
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
/// took them. The writer copies them to the output files itself.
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

/// Send `message` as one line, to the bridge and to the run's `ui.jsonl`:
/// the line written whole, waiting while the pipe is full. A reader gone is
/// no error: the line still goes to `ui.jsonl`. Nothing once [`finish`]
/// has sent the end, or in a process that is no bridged child.
pub fn send(message: &serde_json::Value) -> std::io::Result<()> {
    let Some(a) = ACCEPTED.get() else {
        return Ok(());
    };
    if FINISHED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let mut writer = a.writer.lock().unwrap_or_else(|p| p.into_inner());
    write_line(&mut writer, message)
}

/// [`send`]'s write, under the writer's lock.
fn write_line(writer: &mut Writer, message: &serde_json::Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    if writer.ui.is_none()
        && let Some(ansi) = crate::out::output_ansi_path()
    {
        writer.ui = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(ansi.with_file_name(UI_LOG))
            .ok();
    }
    if let Some(ui) = writer.ui.as_mut() {
        let _ = ui.write_all(&line);
    }
    if writer.gone {
        return Ok(());
    }
    match writer.out.write_all(&line) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            writer.gone = true;
            Ok(())
        }
        Err(e) => Err(e),
    }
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
/// seq]` (`term::lines_linked_and_coloured`); with `ended`, a line still
/// being written too. Those the feed let go meanwhile are added to
/// [`CLI_DROPPED`]. Empty in a process that is no bridged child.
fn cli_lines(ended: bool) -> Vec<serde_json::Value> {
    let Some(a) = ACCEPTED.get() else {
        return vec![];
    };
    if ended {
        a.feed.finish(Source::Stdout);
        a.feed.finish(Source::Stderr);
    }
    let drained = a.feed.drain();
    CLI_DROPPED.fetch_add(drained.dropped, Ordering::SeqCst);
    match crate::engine::std::term::lines_linked_and_coloured(drained) {
        serde_json::Value::Array(lines) => lines,
        _ => vec![],
    }
}

/// The JSON bytes `value` takes.
fn json_len(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

/// `entry`, a CLI line (`[line, links, coloured, seq]`), cut to take at
/// most `room` bytes of JSON where it alone would take more: its text cut
/// to a share of `room` (no character is more than eight bytes as JSON
/// writes it) with `…` where it was cut, its links dropped and its
/// coloured form the cut text, as `feature/bridge.axl` cuts its lines.
fn fit_line(entry: &mut serde_json::Value, room: usize) {
    if json_len(entry) <= room {
        return;
    }
    let Some(parts) = entry.as_array_mut().filter(|p| p.len() >= 3) else {
        return;
    };
    let text = parts[0].as_str().unwrap_or_default();
    let cut: String = text.chars().take((room / 8).max(1)).chain(['…']).collect();
    parts[0] = serde_json::Value::String(cut.clone());
    parts[1] = serde_json::json!([]);
    parts[2] = serde_json::Value::String(cut);
}

/// `lines` as `{"t": "cli", "lines": [...]}` messages whose lines take at
/// most `cap` bytes of JSON each: a burst as several, a line longer than
/// one cut ([`fit_line`]). `dropped`, when there are any, goes on the last
/// as `dropped`; with no lines and nothing dropped, none.
fn cli_messages(lines: Vec<serde_json::Value>, dropped: u64, cap: usize) -> Vec<serde_json::Value> {
    let mut batches: Vec<Vec<serde_json::Value>> = vec![];
    let mut size = 0;
    for mut line in lines {
        fit_line(&mut line, cap);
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
    let last = batches.len().saturating_sub(1);
    batches
        .into_iter()
        .enumerate()
        .map(|(i, lines)| {
            let mut message = serde_json::json!({"t": "cli", "lines": lines});
            if i == last && dropped > 0 {
                message["dropped"] = dropped.into();
            }
            message
        })
        .collect()
}

/// End the bridge, once, after everything this process prints: what is
/// left of the CLI's own output (`{"t": "cli", "lines": [...]}` messages of
/// at most [`MAX_MESSAGE_BYTES`] of lines each, the last with `dropped`
/// when the feed let lines go, when there is any), then `{"t": "exit",
/// "code": N, "cancelled": B}` ([`exit_message`]). From then on the CLI's
/// output goes to fds 1 and 2 again. With `wait` the writer's lock is
/// waited for, as any send waits; without it (a forced exit) the end is
/// skipped while a send holds it.
pub fn finish(wait: bool, code: u8) {
    let Some(a) = ACCEPTED.get() else {
        return;
    };
    let mut writer = if wait {
        a.writer.lock().unwrap_or_else(|p| p.into_inner())
    } else {
        match a.writer.try_lock() {
            Ok(w) => w,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        }
    };
    if FINISHED.swap(true, Ordering::SeqCst) {
        return;
    }
    let lines = cli_lines(true);
    let dropped = CLI_DROPPED.swap(0, Ordering::SeqCst);
    for message in cli_messages(lines, dropped, MAX_MESSAGE_BYTES) {
        let _ = write_line(&mut writer, &message);
    }
    let _ = write_line(&mut writer, &exit_message(code));
}

/// The program a bridged run handed itself over to (`Command.exec()`, run
/// as this process's child: `process.rs`'s `hand_over_bridged`), for the
/// watch that stops a run once its TUI is gone to stop it too; 0 for
/// none.
static HANDED_OVER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Note the program a bridged run handed itself over to ([`HANDED_OVER`]).
pub fn set_handed_over(pid: i32) {
    HANDED_OVER.store(pid, Ordering::SeqCst);
}

/// The program a bridged run handed itself over to, 0 for none or once it
/// was reaped.
pub fn handed_over() -> i32 {
    HANDED_OVER.load(Ordering::SeqCst)
}

/// Who ends a bridged run that handed itself over to a program: nobody
/// yet ([`RUNNING`]), the program by ending ([`ENDED`], claimed by the
/// thread waiting on it, [`handed_over_ended`]), or a stop the program
/// outlasted ([`ENDING`], [`end_handed_over`]). The first claim wins, so the
/// process ends with the program's code or with the stop's, never by a
/// race between them.
static HANDED_OVER_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(RUNNING);
const RUNNING: u8 = 0;
const ENDED: u8 = 1;
const ENDING: u8 = 2;

/// The program a bridged run handed itself over to has ended, seen but not
/// yet reaped, so its pid is still its own: whether the run ends with it
/// (its code, or by its signal), rather than with a stop already ending it
/// ([`end_handed_over`]).
pub fn handed_over_ended() -> bool {
    let _held = HANDED_OVER_SIGNALS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    HANDED_OVER_STATE
        .compare_exchange(RUNNING, ENDED, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Held across a signal to the program a bridged run handed itself over
/// to and the check before it ([`signal_handed_over`]), and across its end
/// being claimed ([`handed_over_ended`]), which comes before it is reaped:
/// a signal goes only to a program not yet reaped, whose pid is its own.
/// Nothing that can block runs under it.
static HANDED_OVER_SIGNALS: Mutex<()> = Mutex::new(());

/// Whether the program a bridged run handed itself over to is still
/// running: there is one, and it has not ended.
pub fn handed_over_running() -> bool {
    handed_over() > 0 && HANDED_OVER_STATE.load(Ordering::SeqCst) == RUNNING
}

/// Send `signal` to the program a bridged run handed itself over to, if it
/// is still running ([`HANDED_OVER_SIGNALS`]); whether it was sent.
#[cfg(unix)]
pub fn signal_handed_over(signal: i32) -> bool {
    let _held = HANDED_OVER_SIGNALS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !handed_over_running() {
        return false;
    }
    // SAFETY: a signal to this process's own child, which cannot be reaped
    // while this is held (its end is claimed under it first).
    unsafe { libc::kill(handed_over(), signal) == 0 }
}

/// End a bridged run whose program (`Command.exec()`, [`HANDED_OVER`]) a
/// stop has outlasted, with `code`: the TUI is told the run ended so
/// (`{"t": "exit"}`, [`finish`]), the program is killed, and the process
/// exits with `code`. Where this process leads its own group (as a run the
/// TUI starts does), everything left in that group, the program's own
/// children among them, is killed as it exits ([`kill_group_after_exit`]).
/// Only while the program has not ended ([`HANDED_OVER_STATE`]): one that
/// has ends the run with its own code, and a second stop waits for the
/// end, as does this one then. Never returns.
#[cfg(unix)]
pub fn end_handed_over(code: u8) -> ! {
    if HANDED_OVER_STATE
        .compare_exchange(RUNNING, ENDING, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        loop {
            std::thread::park();
        }
    }
    finish(false, code);
    crate::engine::temp_console::end();
    // Not yet reaped, as the program had not ended: its pid is its own.
    let pid = handed_over();
    if pid > 0 {
        // SAFETY: a signal to this process's own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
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
/// what it started is reached. Where the helper cannot be made, the group
/// is killed at once, this process with it.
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
                while libc::read(read, (&raw mut byte).cast(), 1) < 0 {}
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

/// Before this process becomes another command (`Command.exec()`): the
/// CLI's lines not yet sent go to the TUI, as [`finish`] sends them at the
/// end, and `{"t": "replaced"}` after them, so the TUI knows the run handed
/// its process over. The bridge stays open for an exec that fails, the
/// task then going on; once the exec succeeds, the descriptor closes with
/// it (close-on-exec), and the program's own output reaches the TUI on the
/// stdout and stderr it inherits, never the bridge or `ui.jsonl`.
pub fn before_exec() {
    let Some(a) = ACCEPTED.get() else {
        return;
    };
    let mut writer = a.writer.lock().unwrap_or_else(|p| p.into_inner());
    if FINISHED.load(Ordering::SeqCst) {
        return;
    }
    let lines = cli_lines(true);
    let dropped = CLI_DROPPED.swap(0, Ordering::SeqCst);
    for message in cli_messages(lines, dropped, MAX_MESSAGE_BYTES) {
        let _ = write_line(&mut writer, &message);
    }
    let _ = write_line(&mut writer, &serde_json::json!({"t": "replaced"}));
}

/// The bridge's last message: `{"t": "exit", "code": N, "cancelled": B}`,
/// `code` the process's exit code and `cancelled` whether its run was
/// stopped (a SIGINT, SIGTERM or hangup recorded on the root token).
fn exit_message(code: u8) -> serde_json::Value {
    let cancelled = crate::engine::cancellation::Signals::global()
        .root()
        .is_cancelled();
    serde_json::json!({"t": "exit", "code": code, "cancelled": cancelled})
}

/// Send `{"t": "terminal"}` and end the bridge: the task this child was
/// asked to run needs the terminal, which the TUI gives it instead.
pub fn refuse_for_terminal() {
    let _ = send(&serde_json::json!({"t": "terminal"}));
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
    fn send<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] message: Value<'v>,
    ) -> anyhow::Result<NoneType> {
        this.downcast_ref_err::<Bridge>().into_anyhow_result()?;
        if message.get_type() != "dict" {
            anyhow::bail!("send() takes a dict, got '{}'", message.get_type());
        }
        send(&message.to_json_value()?)?;
        Ok(NoneType)
    }

    /// The lines the CLI wrote since the last call (its console's, `print()`,
    /// diagnostics, the task's own `ctx.std.io` writes and its children's
    /// output), each `[line, links, coloured, seq]`: `line` with its escape
    /// sequences stripped, `links` its OSC 8 links as `[start, end, url]` by
    /// character, `coloured` the same text with its colour kept, and `seq`
    /// its place in the order lines arrived, counted with `output_feed()`'s
    /// `seqs`. What is left at the end goes to the TUI by itself.
    ///
    /// With `max_chars`, a line whose entry alone would take more than that
    /// as JSON is cut to fit, `…` where it was cut, its links dropped and its
    /// coloured form the cut text.
    fn cli_lines<'v>(
        this: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] max_chars: NoneOr<i32>,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        this.downcast_ref_err::<Bridge>().into_anyhow_result()?;
        let mut lines = cli_lines(false);
        if let NoneOr::Other(max) = max_chars {
            let room = usize::try_from(max)
                .ok()
                .filter(|&m| m > 0)
                .ok_or_else(|| {
                    anyhow::anyhow!("cli_lines(): max_chars must be above 0, got {max}")
                })?;
            for line in &mut lines {
                fit_line(line, room);
            }
        }
        Ok(heap.alloc(serde_json::Value::Array(lines)))
    }

    /// The command line this run was started with, as the task history
    /// keeps it: the program first, each secret flag's value redacted.
    fn command_line<'v>(
        this: Value<'v>,
        eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<String>> {
        this.downcast_ref_err::<Bridge>().into_anyhow_result()?;
        Ok(crate::engine::store::Env::from_eval(eval)?
            .history
            .shown_command_line())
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
        let of = |dir: &Path| run_dir_of(&offer_value(42, 80, 24, false, Some(dir)));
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
        assert_eq!(run_dir_of(&offer_value(42, 80, 24, false, None)), None);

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

    #[test]
    fn an_offer_parses_only_whole() {
        assert_eq!(
            parse(r#"{"pid": 42, "fd": 3, "cols": 120, "rows": 40}"#),
            Some(Offer {
                pid: 42,
                fd: 3,
                cols: 120,
                rows: 40,
                go: None,
            })
        );
        assert_eq!(
            parse(&offer_value(42, 120, 40, true, None)),
            Some(Offer {
                pid: 42,
                fd: 3,
                cols: 120,
                rows: 40,
                go: Some(GO_FD),
            })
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
            r#"{"pid": 42, "fd": 3, "cols": 120, "rows": 40, "go": 3}"#,
            r#"{"pid": 42, "fd": 3, "cols": 120, "rows": 40, "go": "4"}"#,
            r#"{"pid": 42, "fd": 3, "cols": 0, "rows": 40}"#,
            r#"{"pid": 42, "fd": 3, "cols": 70000, "rows": 40}"#,
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    /// Heeded from the parent alone, on an open descriptor; a gone process
    /// that is not the parent means the run's the TUI went first. An offer
    /// carrying `go` is accepted or unwanted, never plain nor a run whose
    /// TUI went first: a child started ahead whose parent died at once
    /// writes no record.
    #[test]
    fn an_offer_is_heeded_from_the_parent_on_an_open_descriptor() {
        let offer = |pid: i32| format!(r#"{{"pid": {pid}, "fd": 3, "cols": 80, "rows": 24}}"#);
        let ahead =
            |pid: i32| format!(r#"{{"pid": {pid}, "fd": 3, "cols": 80, "rows": 24, "go": 4}}"#);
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

        assert!(matches!(
            judge(Some(&ahead(7)), 7, open, alive),
            Verdict::Accepted(Offer {
                go: Some(GO_FD),
                ..
            })
        ));
        assert_eq!(judge(Some(&ahead(7)), 7, closed, alive), Verdict::Unwanted);
        assert_eq!(
            judge(Some(&ahead(7)), 7, |fd| fd == FD, alive),
            Verdict::Unwanted
        );
        assert_eq!(judge(Some(&ahead(7)), 8, open, gone), Verdict::Unwanted);
        assert_eq!(judge(Some(&ahead(7)), 8, open, alive), Verdict::Unwanted);
    }

    /// A burst goes as several messages, each within the cap, in order; a
    /// line too long for one is cut, its links and colour dropped; what
    /// was dropped rides on the last; nothing at all sends nothing.
    #[test]
    fn cli_lines_go_as_messages_within_the_cap() {
        let line = |text: &str, seq: u64| {
            serde_json::json!([text, [[0, 1, "https://x"]], format!("\x1b[31m{text}"), seq])
        };
        let lines: Vec<_> = (0..10).map(|i| line(&"x".repeat(30), i)).collect();
        let cap = 200;
        let messages = cli_messages(lines, 0, cap);
        assert!(messages.len() > 1, "{messages:?}");
        let mut seqs = vec![];
        for m in &messages {
            assert_eq!(m["t"], "cli");
            assert!(m.get("dropped").is_none());
            let taken = m["lines"].as_array().unwrap();
            assert!(taken.iter().map(json_len).sum::<usize>() <= cap, "{m}");
            seqs.extend(taken.iter().map(|l| l[3].as_u64().unwrap()));
        }
        assert_eq!(seqs, (0..10).collect::<Vec<_>>());

        let messages = cli_messages(vec![line(&"é".repeat(500), 7)], 3, cap);
        assert_eq!(messages.len(), 1);
        let cut = &messages[0]["lines"][0];
        assert!(json_len(cut) <= cap, "{cut}");
        assert!(cut[0].as_str().unwrap().ends_with('…'));
        assert_eq!(cut[1], serde_json::json!([]));
        assert_eq!(cut[2], cut[0]);
        assert_eq!(cut[3], 7);
        assert_eq!(messages[0]["dropped"], 3);

        assert_eq!(
            cli_messages(vec![], 2, cap),
            vec![serde_json::json!({"t": "cli", "lines": [], "dropped": 2})]
        );
        assert!(cli_messages(vec![], 0, cap).is_empty());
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
}
