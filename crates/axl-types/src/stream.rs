use anyhow::anyhow;
use starlark::values::Heap;

use std::borrow::Cow;
use std::fmt::Debug;
use std::fmt::Display;
use std::io::IsTerminal;
use std::io::Read;
use std::io::Stderr;
use std::io::Stdin;
use std::io::Stdout;
use std::io::Write;
use std::process::{ChildStderr, ChildStdin, ChildStdout};
use std::sync::Arc;
use std::sync::Mutex;

use allocative::Allocative;
use dupe::Dupe;

use starlark::StarlarkResultExt;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::UnpackValue;
use starlark::values::ValueLike;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;

use crate::stream_iter;
use starlark::values::bytes::StarlarkBytes as Bytes;

/// Asked before every blocking read of stdin: `Some(err)` ends the read with
/// that error instead of waiting for input. The runtime installs one that
/// carries the task's exit once the run is cancelled.
pub type Interrupt = Arc<dyn Fn() -> Option<std::io::Error> + Send + Sync>;

/// The process's stdin, read only once input is actually available so a
/// cancelled run is not stuck behind a prompt nobody will answer.
pub struct StdinSource {
    inner: Stdin,
    interrupt: Mutex<Option<Interrupt>>,
}

impl Debug for StdinSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StdinSource")
    }
}

impl StdinSource {
    pub fn new(inner: Stdin) -> Self {
        Self {
            inner,
            interrupt: Mutex::new(None),
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.inner.is_terminal()
    }

    pub fn set_interrupt(&self, interrupt: Interrupt) {
        if let Ok(mut slot) = self.interrupt.lock() {
            *slot = Some(interrupt);
        }
    }

    /// Wait until stdin has input (or hit EOF), checking the interrupt every
    /// slice. On a platform without `poll` the read simply blocks.
    fn wait_readable(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut pfd = libc::pollfd {
                fd: self.inner.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                let interrupted = self
                    .interrupt
                    .lock()
                    .ok()
                    .and_then(|slot| slot.as_ref().and_then(|check| check()));
                if let Some(err) = interrupted {
                    return Err(err);
                }
                // SAFETY: `pfd` is a valid, initialized pollfd for the call's duration.
                let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
                if ready > 0 {
                    return Ok(());
                }
                if ready < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    // A descriptor `poll` cannot watch: fall back to a
                    // blocking read.
                    return Ok(());
                }
            }
        }
        #[cfg(not(unix))]
        Ok(())
    }
}

impl Read for &StdinSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.wait_readable()?;
        self.inner.lock().read(buf)
    }
}

/// What AXL's writes to stdout and stderr go through; see
/// [`copy_output_to`].
struct OutputHooks {
    /// Copies what was written, as given (to the task history's output
    /// files).
    copy: fn(&[u8]),
    /// What of the given bytes is written.
    shown: for<'a> fn(&'a [u8]) -> Cow<'a, [u8]>,
}

static OUTPUT_HOOKS: std::sync::OnceLock<OutputHooks> = std::sync::OnceLock::new();

/// From now on, what `ctx.std.io.stdout` and `stderr` are given is written
/// as `shown` has it, and copied as given to `copy`. The first call wins.
pub fn copy_output_to(copy: fn(&[u8]), shown: for<'a> fn(&'a [u8]) -> Cow<'a, [u8]>) {
    let _ = OUTPUT_HOOKS.set(OutputHooks { copy, shown });
}

fn copy_output(data: &[u8]) {
    if let Some(hooks) = OUTPUT_HOOKS.get() {
        (hooks.copy)(data);
    }
}

fn shown_output(data: &[u8]) -> Cow<'_, [u8]> {
    match OUTPUT_HOOKS.get() {
        Some(hooks) => (hooks.shown)(data),
        None => Cow::Borrowed(data),
    }
}

/// A child process's output pipe, until a [`LinePoller`] takes it to read
/// on its own thread; then empty, every read of it at its end.
#[derive(Debug)]
pub struct ChildPipe<T>(Option<T>);

impl<T: Read> Read for ChildPipe<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            Some(pipe) => pipe.read(buf),
            None => Ok(0),
        }
    }
}

#[derive(Debug, ProvidesStaticType, Dupe, Clone, NoSerialize, Allocative)]
pub enum Readable {
    Stdin(#[allocative(skip)] Arc<StdinSource>),
    /// A child's stderr, and what redacts its lines as they are polled
    /// (`poller(redact = True)`, [`Readable::redacting`]).
    ChildStderr(
        #[allocative(skip)] Arc<Mutex<ChildPipe<ChildStderr>>>,
        #[allocative(skip)] Option<Redactor>,
    ),
    /// A child's stdout, and what redacts its lines as they are polled.
    ChildStdout(
        #[allocative(skip)] Arc<Mutex<ChildPipe<ChildStdout>>>,
        #[allocative(skip)] Option<Redactor>,
    ),
    /// The read end of a bridge (`Child.bridge()`), closed once its poller
    /// reads its end, as a child's output pipe is; its poller gives a line
    /// too long to keep as a marker a bridge's reader decodes
    /// ([`Overlong::Marker`]).
    Bridge(#[allocative(skip)] Arc<Mutex<ChildPipe<std::io::PipeReader>>>),
    File(#[allocative(skip)] Arc<Mutex<std::fs::File>>),
}

#[derive(Debug, ProvidesStaticType, Dupe, Clone, NoSerialize, Allocative)]
pub enum Writable {
    ChildStdin(#[allocative(skip)] Arc<Mutex<Option<ChildStdin>>>),
    /// The process's stdout, and whether it may carry ANSI color.
    Stdout(#[allocative(skip)] Arc<Mutex<Option<Stdout>>>, bool),
    /// The process's stderr, and whether it may carry ANSI color.
    Stderr(#[allocative(skip)] Arc<Mutex<Option<Stderr>>>, bool),
    File(#[allocative(skip)] Arc<Mutex<Option<std::fs::File>>>),
}

impl Display for Readable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdin(_) => write!(f, "stream<stdin>"),
            Self::ChildStderr(_, _) => write!(f, "stream<child_stderr>"),
            Self::ChildStdout(_, _) => write!(f, "stream<child_stdout>"),
            Self::Bridge(_) => write!(f, "stream<bridge>"),
            Self::File(_) => write!(f, "stream<file>"),
        }
    }
}

impl Display for Writable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChildStdin(_) => write!(f, "stream<child_stdin>"),
            Self::Stderr(..) => write!(f, "stream<stderr>"),
            Self::Stdout(..) => write!(f, "stream<stdout>"),
            Self::File(_) => write!(f, "stream<file>"),
        }
    }
}

impl From<Stdin> for Readable {
    fn from(stdin: Stdin) -> Self {
        Self::Stdin(Arc::new(StdinSource::new(stdin)))
    }
}

/// What a read of stdin on a terminal runs around itself: a full screen
/// holding the terminal gives it back for the read (`suspend`, which says
/// whether it did) and takes it again after (`resume`).
static TERMINAL_INPUT: std::sync::OnceLock<(fn() -> bool, fn())> = std::sync::OnceLock::new();

/// Set what a read of stdin on a terminal runs around itself
/// ([`TERMINAL_INPUT`]); the first call wins.
pub fn set_terminal_input(suspend: fn() -> bool, resume: fn()) {
    let _ = TERMINAL_INPUT.set((suspend, resume));
}

/// Run `read`, a read of stdin, with the terminal given back to it when
/// stdin is one and a screen holds it.
fn with_terminal_input<T>(read: impl FnOnce() -> T) -> T {
    use std::io::IsTerminal;
    let hooks = TERMINAL_INPUT
        .get()
        .filter(|_| std::io::stdin().is_terminal());
    let suspended = hooks.is_some_and(|(suspend, _)| suspend());
    let got = read();
    if let (true, Some((_, resume))) = (suspended, hooks) {
        resume();
    }
    got
}

impl Readable {
    /// Install the check every blocking stdin read makes first. A no-op for
    /// any other source.
    pub fn set_stdin_interrupt(&self, interrupt: Interrupt) {
        if let Readable::Stdin(stdin) = self {
            stdin.set_interrupt(interrupt);
        }
    }
}

impl From<ChildStderr> for Readable {
    fn from(stderr: ChildStderr) -> Self {
        Self::ChildStderr(Arc::new(Mutex::new(ChildPipe(Some(stderr)))), None)
    }
}

/// What redacts a child's output as it is polled: the secrets that child
/// was given, as the runtime redacts them; None for a line with nothing
/// to redact.
#[derive(Clone, Dupe)]
pub struct Redactor(pub Arc<dyn Fn(&str) -> Option<String> + Send + Sync>);

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Redactor")
    }
}

impl Readable {
    /// A child's output that redacts its lines with `redactor` when polled
    /// with `redact = True`; any other stream as it is.
    pub fn redacting(self, redactor: Redactor) -> Self {
        match self {
            Readable::ChildStdout(pipe, _) => Readable::ChildStdout(pipe, Some(redactor)),
            Readable::ChildStderr(pipe, _) => Readable::ChildStderr(pipe, Some(redactor)),
            other => other,
        }
    }

    /// The read end of a bridge, one JSON message a line
    /// ([`Readable::Bridge`]).
    pub fn bridge(pipe: std::io::PipeReader) -> Self {
        Self::Bridge(Arc::new(Mutex::new(ChildPipe(Some(pipe)))))
    }

    /// What its poller gives for a line too long to keep: the marker from
    /// a bridge, a line of text from anything else.
    fn overlong(&self) -> Overlong {
        match self {
            Readable::Bridge(_) => Overlong::Marker,
            _ => Overlong::Text,
        }
    }
}

impl From<ChildStdout> for Readable {
    fn from(stdout: ChildStdout) -> Self {
        Self::ChildStdout(Arc::new(Mutex::new(ChildPipe(Some(stdout)))), None)
    }
}

impl From<ChildStdin> for Writable {
    fn from(stdin: ChildStdin) -> Self {
        Self::ChildStdin(Arc::new(Mutex::new(Some(stdin))))
    }
}

impl Writable {
    /// The process's stdout. `color` is whether it may carry ANSI color, as
    /// the runtime decides it; the stream reports it as `color`.
    pub fn stdout(stdout: Stdout, color: bool) -> Self {
        Self::Stdout(Arc::new(Mutex::new(Some(stdout))), color)
    }

    /// The process's stderr. `color` is whether it may carry ANSI color, as
    /// the runtime decides it; the stream reports it as `color`.
    pub fn stderr(stderr: Stderr, color: bool) -> Self {
        Self::Stderr(Arc::new(Mutex::new(Some(stderr))), color)
    }
}

impl From<std::fs::File> for Writable {
    fn from(file: std::fs::File) -> Self {
        Self::File(Arc::new(Mutex::new(Some(file))))
    }
}

impl<'v> UnpackValue<'v> for Writable {
    type Error = anyhow::Error;

    fn unpack_value_impl(value: values::Value<'v>) -> Result<Option<Self>, Self::Error> {
        Ok(value.downcast_ref::<Writable>().map(|v| v.dupe()))
    }
}

impl<'v> UnpackValue<'v> for Readable {
    type Error = anyhow::Error;

    fn unpack_value_impl(value: values::Value<'v>) -> Result<Option<Self>, Self::Error> {
        let v = value.downcast_ref_err::<Readable>().into_anyhow_result()?;
        Ok(Some(v.dupe()))
    }
}

// --- Reader wrappers for to_boxed_read ---
//
// Both are `Send` by the auto trait alone: `Arc<StdinSource>` because
// `StdinSource` is `Send + Sync`, and `Arc<Mutex<T>>` exactly when `T: Send`.

struct StdinReader(Arc<StdinSource>);

impl Read for StdinReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        (&*self.0).read(buf)
    }
}

struct ArcMutexReader<T>(Arc<Mutex<T>>);

impl<T: Read> Read for ArcMutexReader<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().read(buf)
    }
}

struct OwnedReader<T: Read>(T);

impl<T: Read> Read for OwnedReader<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Readable {
    /// This stream as a reader of its own: a child's pipe taken out of the
    /// stream (which then reads as ended), so it is closed once the reader
    /// is dropped; any other stream shared, as [`Self::to_boxed_read`].
    fn take_boxed_read(&self) -> Box<dyn Read + Send> {
        match self {
            Readable::ChildStdout(arc, _) => {
                let pipe = arc.lock().unwrap().0.take();
                Box::new(OwnedReader(ChildPipe(pipe)))
            }
            Readable::ChildStderr(arc, _) => {
                let pipe = arc.lock().unwrap().0.take();
                Box::new(OwnedReader(ChildPipe(pipe)))
            }
            Readable::Bridge(arc) => {
                let pipe = arc.lock().unwrap().0.take();
                Box::new(OwnedReader(ChildPipe(pipe)))
            }
            _ => self.to_boxed_read(),
        }
    }

    /// Produce a boxed `Read + Send` from this `Readable`.
    pub fn to_boxed_read(&self) -> Box<dyn Read + Send> {
        match self {
            Readable::Stdin(arc) => Box::new(StdinReader(arc.clone())),
            Readable::ChildStdout(arc, _) => Box::new(ArcMutexReader(arc.clone())),
            Readable::ChildStderr(arc, _) => Box::new(ArcMutexReader(arc.clone())),
            Readable::Bridge(arc) => Box::new(ArcMutexReader(arc.clone())),
            Readable::File(arc) => Box::new(ArcMutexReader(arc.clone())),
        }
    }
}

#[starlark_value(type = "std.io.Readable")]
impl<'v> values::StarlarkValue<'v> for Readable {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("readable_methods", readable_methods);
        Some(RES.methods())
    }

    unsafe fn iterate(
        &self,
        _me: values::Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<values::Value<'v>> {
        Ok(heap.alloc_simple(stream_iter::ReadIterator::new(self.dupe())))
    }
}

starlark_simple_value!(Readable);

/// The longest line a [`LinePoller`] keeps. Room for a bridge message
/// (`feature/bridge.axl`), which keeps well under it; a longer line comes
/// as [`Overlong`] says instead.
const MAX_POLLED_LINE: usize = 16 << 20;

/// What a [`LinePoller`] gives for a line longer than [`MAX_POLLED_LINE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlong {
    /// A line of text saying how long it was: any stream's.
    Text,
    /// `{"t": "overlong", "bytes": N}`, rather than a part of the line
    /// that a reader decoding each line would fail on, so a bridge's reader
    /// can tell a message was lost and how big it was: a bridge's alone
    /// ([`Readable::Bridge`]).
    Marker,
}

impl Overlong {
    /// What stands for a line `bytes` long, its end left out.
    fn line(self, bytes: usize) -> String {
        match self {
            Overlong::Text => format!("(a line of {bytes} bytes was too long to keep)"),
            Overlong::Marker => format!(r#"{{"t": "overlong", "bytes": {bytes}}}"#),
        }
    }
}

/// The most lines a [`LinePoller`] holds unpolled: past them its thread
/// waits, and so does the writer, on a full pipe, so a stream written
/// faster than it is polled holds no more than these in memory.
const MAX_UNPOLLED_LINES: usize = 4096;

/// The most bytes of lines a [`LinePoller`] holds unpolled, which bounds
/// its memory as [`MAX_UNPOLLED_LINES`] alone does not (that many lines of
/// up to [`MAX_POLLED_LINE`] each): past it its thread waits as it does
/// past those lines. A line longer than what is left waits until nothing
/// else is held, then is kept alone, so one as long as [`MAX_POLLED_LINE`]
/// still comes.
const MAX_UNPOLLED_BYTES: usize = 32 << 20;

/// The bytes of a [`LinePoller`]'s lines not yet polled, which its thread
/// waits on past its budget, and whether the poller was closed or dropped,
/// which ends that wait.
#[derive(Debug, Default)]
struct HeldBytes {
    bytes: Mutex<usize>,
    freed: std::sync::Condvar,
    closed: std::sync::atomic::AtomicBool,
}

impl HeldBytes {
    /// Wait until `len` more bytes fit in `budget` (at once with nothing
    /// held), then count them: false, counting nothing, once the poller is
    /// closed or gone.
    fn admit(&self, len: usize, budget: usize) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let mut held = self.bytes.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if self.closed.load(SeqCst) {
                return false;
            }
            if *held == 0 || *held + len <= budget {
                *held += len;
                return true;
            }
            held = self.freed.wait(held).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// `len` bytes polled: no longer held.
    fn release(&self, len: usize) {
        let mut held = self.bytes.lock().unwrap_or_else(|p| p.into_inner());
        *held = held.saturating_sub(len);
        self.freed.notify_all();
    }

    /// The poller closed or gone: a wait in [`HeldBytes::admit`] ends.
    fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        let _held = self.bytes.lock().unwrap_or_else(|p| p.into_inner());
        self.freed.notify_all();
    }
}

/// A stream's lines, read on a thread of their own as they come, for a
/// caller that cannot wait on them (a full screen polling a child process's
/// output between frames): `poll()` takes those read so far, at most
/// [`MAX_UNPOLLED_LINES`] and [`MAX_UNPOLLED_BYTES`] ahead of it.
#[derive(Debug, derive_more::Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.io.LinePoller>")]
pub struct LinePoller {
    #[allocative(skip)]
    lines: Mutex<std::sync::mpsc::Receiver<Option<String>>>,
    #[allocative(skip)]
    ended: std::sync::atomic::AtomicBool,
    /// The bytes of the lines read and not yet polled.
    #[allocative(skip)]
    held: Arc<HeldBytes>,
    /// What redacts each line as it is polled, if anything does.
    #[allocative(skip)]
    redact: Option<Redactor>,
}

starlark_simple_value!(LinePoller);

impl Drop for LinePoller {
    /// Its thread, waiting on the byte budget, throws the rest away.
    fn drop(&mut self) {
        self.held.close();
    }
}

impl LinePoller {
    /// Drop the receiver, so the reading thread throws the rest of the
    /// stream away, and read as ended: `close()`.
    fn close(&self) {
        *self.lines.lock().unwrap() = std::sync::mpsc::channel().1;
        self.held.close();
        self.ended.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Read `reader` on a new thread until it ends, line by line, a line
    /// past [`MAX_POLLED_LINE`] given as `overlong` says, at most
    /// [`MAX_UNPOLLED_BYTES`] of them held unpolled.
    pub fn spawn(reader: Box<dyn Read + Send>, overlong: Overlong) -> std::io::Result<Self> {
        Self::spawn_within(reader, overlong, MAX_UNPOLLED_BYTES)
    }

    /// Redact each line with `redactor` as it is polled.
    pub fn redacting(mut self, redactor: Redactor) -> Self {
        self.redact = Some(redactor);
        self
    }

    /// [`LinePoller::spawn`], at most `budget` bytes of lines held unpolled.
    fn spawn_within(
        mut reader: Box<dyn Read + Send>,
        overlong: Overlong,
        budget: usize,
    ) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(MAX_UNPOLLED_LINES);
        let held = Arc::new(HeldBytes::default());
        let holding = held.clone();
        std::thread::Builder::new()
            .name("line-poller".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                let mut line = Vec::new();
                // The bytes of the line being read past `MAX_POLLED_LINE`.
                let mut over = 0usize;

                // Once nobody takes the lines (closed or dropped), the stream
                // is still read to its end and thrown away, so a writer is
                // never blocked on a full pipe nor a line kept.
                let mut discarding = false;
                let send = |line: &mut Vec<u8>, over: &mut usize| {
                    let text = if *over > 0 {
                        overlong.line(line.len() + std::mem::take(over))
                    } else {
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        String::from_utf8_lossy(line).into_owned()
                    };
                    line.clear();
                    holding.admit(text.len(), budget) && tx.send(Some(text)).is_ok()
                };
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    if discarding {
                        continue;
                    }
                    for &b in &buf[..n] {
                        if b == b'\n' {
                            if !send(&mut line, &mut over) {
                                discarding = true;
                                break;
                            }
                        } else if line.len() < MAX_POLLED_LINE {
                            line.push(b);
                        } else {
                            over += 1;
                        }
                    }
                }
                if (!line.is_empty() || over > 0) && !discarding {
                    send(&mut line, &mut over);
                }
                let _ = tx.send(None);
            })?;
        Ok(Self {
            lines: Mutex::new(rx),
            ended: Default::default(),
            held,
            redact: None,
        })
    }
}

#[starlark_value(type = "std.io.LinePoller")]
impl<'v> values::StarlarkValue<'v> for LinePoller {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("line_poller_methods", line_poller_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn line_poller_methods(registry: &mut MethodsBuilder) {
    /// The lines read since the last call, oldest first, at most `limit`
    /// (the rest come next time), each without its line ending. Waits up to
    /// `timeout_ms` for the first when there is none yet; 0, the default,
    /// never waits. Lines not yet polled are held up to 4096 of them and
    /// 32 MiB, past which the stream is read no further until a poll takes
    /// some. A line longer than 16 MiB is not kept: in its place
    /// comes `(a line of N bytes was too long to keep)`, N its length in
    /// bytes, or, from a bridge (`Child.bridge()`), the message
    /// `{"t": "overlong", "bytes": N}`.
    fn poll<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = 0)] timeout_ms: u32,
        #[starlark(require = named, default = 10000)] limit: u32,
    ) -> anyhow::Result<Vec<String>> {
        let me = this.downcast_ref_err::<LinePoller>().into_anyhow_result()?;
        let rx = me.lines.lock().unwrap();
        let mut out = vec![];
        let mut first = timeout_ms > 0;
        while out.len() < limit as usize {
            let got = if first {
                first = false;
                rx.recv_timeout(std::time::Duration::from_millis(u64::from(timeout_ms)))
                    .map_err(|_| ())
            } else {
                rx.try_recv().map_err(|_| ())
            };
            match got {
                Ok(Some(line)) => {
                    me.held.release(line.len());
                    let redacted = me.redact.as_ref().and_then(|r| (r.0)(&line));
                    out.push(redacted.unwrap_or(line));
                }
                Ok(None) => {
                    me.ended.store(true, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                Err(()) => break,
            }
        }
        Ok(out)
    }

    /// Whether the stream has ended and every line of it was polled.
    #[starlark(attribute)]
    fn ended<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let me = this.downcast_ref_err::<LinePoller>().into_anyhow_result()?;
        Ok(me.ended.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Stop keeping lines: those not yet polled are dropped, and the rest of
    /// the stream is read to its end and thrown away, so one something
    /// still writes to (a process left behind) neither grows in memory nor
    /// blocks its writer on a full pipe. `poll()` then gives nothing, and
    /// `ended` is True.
    fn close<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        this.downcast_ref_err::<LinePoller>()
            .into_anyhow_result()?
            .close();
        Ok(NoneType)
    }
}

#[starlark_module]
fn readable_methods(registry: &mut MethodsBuilder) {
    /// Returns true if the underlying stream is connected to a terminal/tty.
    #[starlark(attribute)]
    fn is_tty<'v>(this: values::Value) -> anyhow::Result<bool> {
        let io = this.downcast_ref_err::<Readable>().into_anyhow_result()?;
        Ok(match &*io {
            Readable::Stdin(stdin) => stdin.is_terminal(),
            Readable::ChildStderr(_, _) => false,
            Readable::Bridge(_) => false,
            Readable::ChildStdout(_, _) => false,
            Readable::File(_) => false,
        })
    }

    /// Read this stream's lines on a thread of their own, as they come, for
    /// a caller that cannot wait on them: the `std.io.LinePoller`'s
    /// `poll()` takes those read so far. Not for stdin, which a screen's
    /// keys read. A child's output is the poller's from then on: the stream
    /// reads as ended, and the pipe is closed once the poller's thread
    /// reads its end (after `close()` too, the rest thrown away). With
    /// `redact = True`, for a child's stdout or stderr alone, each line is
    /// redacted as it is polled of the secrets that child was given (the
    /// values of the variables a run the TUI typed was given,
    /// `ASPECT_TUI_TYPED`, as its output files redact them), a child given
    /// none read as it is; any other stream has nothing to redact with and
    /// fails (a bridge's messages are redacted as they are sent).
    fn poller<'v>(
        this: values::Value,
        #[starlark(require = named, default = false)] redact: bool,
    ) -> anyhow::Result<LinePoller> {
        let io = this.downcast_ref_err::<Readable>().into_anyhow_result()?;
        if matches!(&*io, Readable::Stdin(_)) {
            return Err(anyhow!("stdin cannot be polled; a screen reads its keys"));
        }
        let redactor = match &*io {
            Readable::ChildStdout(_, r) | Readable::ChildStderr(_, r) => r.clone(),
            _ if redact => {
                return Err(anyhow!(
                    "only a child's stdout or stderr is redacted as it is polled; this stream has nothing to redact with"
                ));
            }
            _ => None,
        };
        let poller = LinePoller::spawn(io.take_boxed_read(), io.overlong())?;
        Ok(match redactor.filter(|_| redact) {
            Some(r) => poller.redacting(r),
            None => poller,
        })
    }

    /// Reads bytes from this source.
    ///
    /// If `size` is provided, reads up to that many bytes.
    /// If `size` is not provided, reads until EOF.
    /// Returns the bytes read.
    fn read<'v>(
        this: values::Value,
        #[starlark(require=pos, default = -1)] size: i32,
    ) -> anyhow::Result<Bytes> {
        let io = this.downcast_ref_err::<Readable>().into_anyhow_result()?;

        if size < 0 {
            // Read until EOF
            let mut buf = Vec::new();
            match &*io {
                Readable::Stdin(stdin) => {
                    with_terminal_input(|| (&**stdin).read_to_end(&mut buf))?;
                }
                Readable::ChildStderr(stderr, _) => {
                    stderr.lock().unwrap().read_to_end(&mut buf)?;
                }
                Readable::Bridge(pipe) => {
                    pipe.lock().unwrap().read_to_end(&mut buf)?;
                }
                Readable::ChildStdout(stdout, _) => {
                    stdout.lock().unwrap().read_to_end(&mut buf)?;
                }
                Readable::File(file) => {
                    file.lock().unwrap().read_to_end(&mut buf)?;
                }
            };
            Ok(Bytes::new(buf.as_slice()))
        } else {
            // Read up to size bytes
            let mut buf = vec![0u8; size as usize];
            let bytes_read = match &*io {
                Readable::Stdin(stdin) => with_terminal_input(|| (&**stdin).read(&mut buf))?,
                Readable::ChildStderr(stderr, _) => stderr.lock().unwrap().read(&mut buf)?,
                Readable::Bridge(pipe) => pipe.lock().unwrap().read(&mut buf)?,
                Readable::ChildStdout(stdout, _) => stdout.lock().unwrap().read(&mut buf)?,
                Readable::File(file) => file.lock().unwrap().read(&mut buf)?,
            };
            buf.truncate(bytes_read);
            Ok(Bytes::new(buf.as_slice()))
        }
    }

    /// Reads all bytes until EOF in this source and returns a string.
    ///
    /// If successful, this function will return all bytes as a string.
    fn read_to_string<'v>(this: values::Value) -> anyhow::Result<String> {
        let io = this.downcast_ref_err::<Readable>().into_anyhow_result()?;
        let mut buf = String::new();
        let _size = match &*io {
            Readable::Stdin(stdin) => with_terminal_input(|| (&**stdin).read_to_string(&mut buf))?,
            Readable::ChildStderr(stderr, _) => stderr.lock().unwrap().read_to_string(&mut buf)?,
            Readable::Bridge(pipe) => pipe.lock().unwrap().read_to_string(&mut buf)?,
            Readable::ChildStdout(stdout, _) => stdout.lock().unwrap().read_to_string(&mut buf)?,
            Readable::File(file) => file.lock().unwrap().read_to_string(&mut buf)?,
        };

        Ok(buf)
    }
}

#[starlark_value(type = "std.io.Writable")]
impl<'v> values::StarlarkValue<'v> for Writable {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("writable_methods", writable_methods);
        Some(RES.methods())
    }
}

starlark_simple_value!(Writable);

/// `data` written to fd 1 or 2 (std's handle, which `lock` locks only
/// once the stream's turn is held), as the hooks show it
/// ([`shown_output`]), or to the route that takes it, and with `copy`
/// copied as given ([`copy_output`]); see [`write_shown`].
fn write_std_stream<W: Write>(
    fd: i32,
    lock: impl FnOnce() -> W,
    data: &[u8],
    copy: bool,
) -> anyhow::Result<u32> {
    write_shown(fd, lock, data, shown_output(data), |written| {
        if copy {
            copy_output(written)
        }
    })
}

/// [`write_std_stream`] of `data` as `shown` (`data`, or `data` with bytes
/// taken out), `copy` given `data` once written. Written whole, so a
/// reader of the stream (a bridge's parent) never gets a message cut where
/// the pipe was full: all of `data` or an error, all of it to a reader that
/// has gone (see `ignore_broken_pipe`).
fn write_shown<W: Write>(
    fd: i32,
    lock: impl FnOnce() -> W,
    data: &[u8],
    shown: Cow<'_, [u8]>,
    copy: impl FnOnce(&[u8]),
) -> anyhow::Result<u32> {
    let _turn = crate::terminal::turn(fd);
    if crate::terminal::routed(fd, &shown) {
        copy(data);
        return Ok(data.len() as u32);
    }
    match lock().write_all(&shown) {
        Ok(()) => {
            crate::terminal::wrote(fd, &shown);
            copy(data);
            Ok(data.len() as u32)
        }
        // Reported as written; see `ignore_broken_pipe`.
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
            copy(data);
            Ok(data.len() as u32)
        }
        Err(err) => Err(anyhow!(err)),
    }
}

/// Swallow `BrokenPipe` on the inherited console streams.
///
/// A departed reader (`aspect build … | head`) is not a task failure: the task
/// must still finish and report its result, or its status-surface entry is
/// stranded showing "running". Applies to writes *and* flushes — stdout is
/// line-buffered, so a write with no newline is buffered and reports success,
/// and the `BrokenPipe` first surfaces at the flush.
///
/// Only for `Stdout`/`Stderr`. A `File` or a child's stdin failing is a real
/// error and still propagates.
fn ignore_broken_pipe(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// Whether the process's stdout and stderr were terminals before something
/// that redirects them (a feature's full screen) did, while it does: what
/// [`stdout_is_terminal`], [`stderr_is_terminal`] and `is_tty` report then.
static REMEMBERED_TTY: std::sync::Mutex<Option<(bool, bool)>> = std::sync::Mutex::new(None);

/// Remember `(stdout, stderr)`'s terminal state across a redirect, or forget
/// it (None) once it is undone.
pub fn remember_tty(state: Option<(bool, bool)>) {
    *REMEMBERED_TTY.lock().unwrap_or_else(|e| e.into_inner()) = state;
}

fn remembered_tty() -> Option<(bool, bool)> {
    *REMEMBERED_TTY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether stdout is a terminal, as it was before a redirect [`remember_tty`]
/// knows of.
pub fn stdout_is_terminal() -> bool {
    remembered_tty().map_or_else(|| std::io::stdout().is_terminal(), |(out, _)| out)
}

/// Whether stderr is a terminal, as it was before a redirect [`remember_tty`]
/// knows of.
pub fn stderr_is_terminal() -> bool {
    remembered_tty().map_or_else(|| std::io::stderr().is_terminal(), |(_, err)| err)
}

#[starlark_module]
fn writable_methods(registry: &mut MethodsBuilder) {
    /// Returns true if the underlying stream is connected to a terminal/tty;
    /// for stdout and stderr, as it was before a feature's full screen
    /// redirected it, while it does.
    #[starlark(attribute)]
    fn is_tty<'v>(this: values::Value) -> anyhow::Result<bool> {
        let io = this.downcast_ref_err::<Writable>().into_anyhow_result()?;
        match &*io {
            Writable::Stdout(..) if remembered_tty().is_some() => return Ok(stdout_is_terminal()),
            Writable::Stderr(..) if remembered_tty().is_some() => return Ok(stderr_is_terminal()),
            _ => {}
        }
        Ok(match &*io {
            Writable::ChildStdin(_) => false,
            Writable::Stdout(out, _) => {
                let guard = out.lock().unwrap();
                guard.as_ref().map(|s| s.is_terminal()).unwrap_or(false)
            }
            Writable::Stderr(err, _) => {
                let guard = err.lock().unwrap();
                guard.as_ref().map(|s| s.is_terminal()).unwrap_or(false)
            }
            Writable::File(_) => false,
        })
    }

    /// Whether lines written here may carry ANSI color, by the rules clap
    /// colors `--help` with: never under a non-empty `NO_COLOR`, always under
    /// a non-empty `CLICOLOR_FORCE`, never under `CLICOLOR=0`, and otherwise
    /// on a terminal whose `TERM` is not `dumb` (and, off Windows, is set), or
    /// with `CLICOLOR` or `CI` set. `std.io.stderr` also colors on a CI host
    /// whose log renders ANSI (GitHub Actions, Buildkite, CircleCI, GitLab
    /// CI). In a run the TUI started, `std.io.stdout` and `std.io.stderr`
    /// count as on a terminal, as the TUI shows them on its screen. Never on
    /// any other stream (files, a child's stdin).
    #[starlark(attribute)]
    fn color<'v>(this: values::Value) -> anyhow::Result<bool> {
        let io = this.downcast_ref_err::<Writable>().into_anyhow_result()?;
        Ok(match &*io {
            Writable::Stdout(_, color) | Writable::Stderr(_, color) => *color,
            Writable::ChildStdin(_) | Writable::File(_) => false,
        })
    }

    /// Writes a buffer into this writer, returning how many bytes were
    /// written: all of it to a child's stdin, or to a reader that has gone
    /// (a broken pipe, reported as written: the child's exit says how it
    /// went).
    ///
    /// What is written to stdout or stderr is also copied to the task
    /// history's `output.log` and `output.ansi`; `copy = False` leaves it
    /// out of them. On stdout and stderr, the markers of `unlinked` text
    /// are taken out first: no stream links, so they only mark it for the
    /// copy.
    fn write<'v>(
        this: values::Value,
        #[starlark(require = pos)] buf: values::Value,
        #[starlark(require = named, default = true)] copy: bool,
    ) -> anyhow::Result<u32> {
        let io = this.downcast_ref_err::<Writable>().into_anyhow_result()?;
        let data: &[u8] = if let Some(s) = buf.unpack_str() {
            s.as_bytes()
        } else if let Some(b) = buf.downcast_ref::<Bytes>() {
            b.as_bytes()
        } else {
            return Err(anyhow!("write() expects a string or bytes"));
        };
        match &*io {
            Writable::ChildStdin(stdin) => {
                let mut guard = stdin.lock().unwrap();
                let inner = guard.as_mut().ok_or_else(|| anyhow!("stream is closed"))?;
                match inner.write_all(data) {
                    Ok(()) => Ok(data.len() as u32),
                    // A child that exited before reading it all: reported as
                    // written, as on stdout (`ignore_broken_pipe`); its exit
                    // status says how it went.
                    Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                        Ok(data.len() as u32)
                    }
                    Err(err) => Err(anyhow!(err)),
                }
            }
            Writable::Stdout(stdout, _) => {
                let mut guard = stdout.lock().unwrap();
                let inner = guard.as_mut().ok_or_else(|| anyhow!("stream is closed"))?;
                write_std_stream(1, || inner.lock(), data, copy)
            }
            Writable::Stderr(stderr, _) => {
                let mut guard = stderr.lock().unwrap();
                let inner = guard.as_mut().ok_or_else(|| anyhow!("stream is closed"))?;
                write_std_stream(2, || inner.lock(), data, copy)
            }
            Writable::File(file) => {
                let mut guard = file.lock().unwrap();
                let inner = guard.as_mut().ok_or_else(|| anyhow!("stream is closed"))?;
                inner
                    .write(data)
                    .map(|f| f as u32)
                    .map_err(|err| anyhow!(err))
            }
        }
    }

    /// Flushes this output stream, ensuring that all intermediately buffered
    /// contents reach their destination.
    fn flush<'v>(this: values::Value) -> anyhow::Result<NoneType> {
        let io = this.downcast_ref_err::<Writable>().into_anyhow_result()?;
        match &*io {
            Writable::ChildStdin(stdin) => {
                let mut guard = stdin.lock().unwrap();
                if let Some(inner) = guard.as_mut() {
                    inner.flush()?;
                }
            }
            Writable::Stdout(stdout, _) => {
                let mut guard = stdout.lock().unwrap();
                if let Some(inner) = guard.as_mut() {
                    let _turn = crate::terminal::turn(1);
                    ignore_broken_pipe(inner.lock().flush())?;
                }
            }
            Writable::Stderr(stderr, _) => {
                let mut guard = stderr.lock().unwrap();
                if let Some(inner) = guard.as_mut() {
                    let _turn = crate::terminal::turn(2);
                    ignore_broken_pipe(inner.lock().flush())?;
                }
            }
            Writable::File(file) => {
                if let Some(inner) = file.lock().unwrap().as_mut() {
                    inner.flush()?;
                }
            }
        };
        Ok(NoneType)
    }

    /// Closes this output stream. This drops the underlying handle, and
    /// subsequent writes will fail with "stream is closed".
    fn close<'v>(this: values::Value) -> anyhow::Result<NoneType> {
        let io = this.downcast_ref_err::<Writable>().into_anyhow_result()?;
        match &*io {
            Writable::ChildStdin(stdin) => {
                stdin
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow!("stream is already closed"))?;
            }
            Writable::Stdout(stdout, _) => {
                stdout
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow!("stream is already closed"))?;
            }
            Writable::Stderr(stderr, _) => {
                stderr
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow!("stream is already closed"))?;
            }
            Writable::File(file) => {
                file.lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| anyhow!("stream is already closed"))?;
            }
        };
        Ok(NoneType)
    }
}

#[cfg(test)]
mod broken_pipe_tests {
    use super::ignore_broken_pipe;
    use std::io::{Error, ErrorKind};

    #[test]
    fn broken_pipe_is_swallowed() {
        let r = ignore_broken_pipe(Err(Error::new(ErrorKind::BrokenPipe, "reader left")));
        assert!(
            r.is_ok(),
            "a departed console reader must not fail the task"
        );
    }

    #[test]
    fn other_errors_still_propagate() {
        // A full disk or a closed file descriptor is a real failure — only a
        // reader walking away from the console is benign.
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other] {
            let r = ignore_broken_pipe(Err(Error::new(kind, "real failure")));
            assert!(r.is_err(), "{kind:?} must propagate");
        }
    }

    #[test]
    fn success_passes_through() {
        assert!(ignore_broken_pipe(Ok(())).is_ok());
    }
}

#[cfg(test)]
mod remembered_tty_tests {
    use super::*;

    /// While a redirect is remembered, the terminal state is the one from
    /// before it, whatever the descriptors are now; forgotten, it is theirs.
    #[test]
    fn a_remembered_terminal_outlasts_the_redirect() {
        let was = (
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        );
        remember_tty(Some((!was.0, !was.1)));
        let during = (stdout_is_terminal(), stderr_is_terminal());
        remember_tty(None);
        assert_eq!(during, (!was.0, !was.1));
        assert_eq!((stdout_is_terminal(), stderr_is_terminal()), was);
    }

    /// A line past the cap comes as what stands for it, naming its length:
    /// a line of text from any stream, the marker from a bridge; the lines
    /// around it as they were.
    #[test]
    fn an_overlong_line_comes_as_text_or_a_bridges_marker() {
        let mut stream = b"before\n".to_vec();
        stream.extend(std::iter::repeat_n(b'x', MAX_POLLED_LINE + 5));
        stream.extend_from_slice(b"\nafter\n");
        stream.extend(std::iter::repeat_n(b'y', MAX_POLLED_LINE + 1));
        let lines = |overlong: Overlong| -> Vec<String> {
            let reader = Box::new(std::io::Cursor::new(stream.clone()));
            let poller = LinePoller::spawn(reader, overlong).unwrap();
            let rx = poller.lines.lock().unwrap();
            std::iter::from_fn(|| {
                rx.recv_timeout(std::time::Duration::from_secs(10))
                    .ok()
                    .flatten()
            })
            .collect()
        };
        let (long, longer) = (MAX_POLLED_LINE + 5, MAX_POLLED_LINE + 1);
        assert_eq!(
            lines(Overlong::Text),
            vec![
                "before".to_string(),
                format!("(a line of {long} bytes was too long to keep)"),
                "after".to_string(),
                format!("(a line of {longer} bytes was too long to keep)"),
            ]
        );
        assert_eq!(
            lines(Overlong::Marker),
            vec![
                "before".to_string(),
                format!(r#"{{"t": "overlong", "bytes": {long}}}"#),
                "after".to_string(),
                format!(r#"{{"t": "overlong", "bytes": {longer}}}"#),
            ]
        );
    }

    /// Only a bridge's poller gives the marker: a child's output pipe, as
    /// any stream but a bridge, gives the line of text.
    #[test]
    fn only_a_bridges_poller_gives_the_marker() {
        let (read, _write) = std::io::pipe().unwrap();
        assert_eq!(Readable::bridge(read).overlong(), Overlong::Marker);
        let mut child = std::process::Command::new("true")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = Readable::from(child.stdout.take().unwrap());
        let stderr = Readable::from(child.stderr.take().unwrap());
        assert_eq!(stdout.overlong(), Overlong::Text);
        assert_eq!(stderr.overlong(), Overlong::Text);
        child.wait().unwrap();
    }

    /// A stream written faster than it is polled is read no further than
    /// the byte budget allows (and the line its thread holds back), and
    /// every line still comes, in order, as polls free the budget; a line
    /// longer than the budget comes once nothing else is held.
    #[test]
    fn a_poller_holds_no_more_than_its_byte_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        /// One 10-byte line a read, `count` of them, the last longer than
        /// the budget; how many were read.
        struct Lines(Arc<AtomicUsize>, usize);
        impl std::io::Read for Lines {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let i = self.0.fetch_add(1, SeqCst);
                if i >= self.1 {
                    return Ok(0);
                }
                let line = if i + 1 == self.1 {
                    format!("{}\n", "z".repeat(99))
                } else {
                    format!("line {i:04}\n")
                };
                buf[..line.len()].copy_from_slice(line.as_bytes());
                Ok(line.len())
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let poller =
            LinePoller::spawn_within(Box::new(Lines(reads.clone(), 40)), Overlong::Text, 50)
                .unwrap();
        // Room for five 9-byte lines held, a sixth waiting to be: no more is
        // read however long the thread runs.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(reads.load(SeqCst) <= 6, "read {}", reads.load(SeqCst));
        let mut got = vec![];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !poller.ended.load(std::sync::atomic::Ordering::Relaxed) {
            assert!(std::time::Instant::now() < deadline, "got {got:?}");
            let rx = poller.lines.lock().unwrap();
            match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(Some(line)) => {
                    poller.held.release(line.len());
                    got.push(line);
                }
                Ok(None) => poller
                    .ended
                    .store(true, std::sync::atomic::Ordering::Relaxed),
                Err(_) => {}
            }
        }
        let mut want: Vec<String> = (0..39).map(|i| format!("line {i:04}")).collect();
        want.push("z".repeat(99));
        assert_eq!(got, want);
    }

    /// Closed, a poller keeps nothing of a stream that never ends, and
    /// still reads it, so its writer is never blocked.
    #[test]
    fn a_closed_poller_drains_an_endless_stream_keeping_nothing() {
        struct Endless(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl std::io::Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                // Long enough to outlast the test, then over, so its thread ends.
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 1_000_000 {
                    return Ok(0);
                }
                buf.fill(b'\n');
                Ok(buf.len())
            }
        }
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let poller = LinePoller::spawn(Box::new(Endless(reads.clone())), Overlong::Text).unwrap();
        poller.close();
        let at_close = reads.load(std::sync::atomic::Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while reads.load(std::sync::atomic::Ordering::SeqCst) < at_close + 100 {
            assert!(
                std::time::Instant::now() < deadline,
                "the stream stopped being read"
            );
            std::thread::yield_now();
        }
        assert!(
            poller.lines.lock().unwrap().try_recv().is_err(),
            "nothing kept"
        );
        assert!(poller.ended.load(std::sync::atomic::Ordering::Relaxed));
    }
}

#[cfg(test)]
mod write_count_tests {
    use super::{Cow, Write, write_shown};

    /// A writer that takes at most two bytes a `write`.
    struct Short<'a>(&'a mut Vec<u8>);

    impl Write for Short<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = buf.len().min(2);
            self.0.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A write counts in the bytes it was given, and copies those, and goes
    /// whole however little the stream takes at a time: as given, or as
    /// shown with bytes taken out.
    #[test]
    fn a_write_counts_in_the_bytes_it_was_given() {
        // `write_shown` notes where it left stdout's target, which the
        // terminal tests read.
        let _serial = crate::terminal::tests::serial();
        let (mut sink, mut copied) = (vec![], vec![]);
        let n = write_shown(
            1,
            || Short(&mut sink),
            b"abcdef",
            Cow::Borrowed(b"abcdef"),
            |b| copied = b.to_vec(),
        );
        assert_eq!(
            (n.unwrap(), &sink[..], &copied[..]),
            (6, &b"abcdef"[..], &b"abcdef"[..])
        );
        let (mut sink, mut copied) = (vec![], vec![]);
        let n = write_shown(
            1,
            || Short(&mut sink),
            b"a<m>bcdef",
            Cow::Owned(b"abcdef".to_vec()),
            |b| copied = b.to_vec(),
        );
        assert_eq!(
            (n.unwrap(), &sink[..], &copied[..]),
            (9, &b"abcdef"[..], &b"a<m>bcdef"[..])
        );
    }
}

#[cfg(test)]
mod send_tests {
    use super::*;
    use std::io::Cursor;
    use std::marker::PhantomData;
    use std::rc::Rc;

    /// `Probe::<T>::IS_SEND` names the inherent const when `T: Send` and
    /// falls back to [`SendFallback`]'s otherwise, so a const assertion can
    /// check that a type is *not* `Send`.
    struct Probe<T: ?Sized>(PhantomData<T>);

    trait SendFallback {
        const IS_SEND: bool = false;
    }

    impl<T: ?Sized> SendFallback for Probe<T> {}

    impl<T: ?Sized + Send> Probe<T> {
        const IS_SEND: bool = true;
    }

    /// A reader that must stay on its thread.
    type RcReader = Cursor<Rc<[u8]>>;

    // The probe tells the two apart, so the negative assertions below are
    // not vacuous.
    const _: () = assert!(Probe::<Cursor<Vec<u8>>>::IS_SEND);
    const _: () = assert!(!Probe::<RcReader>::IS_SEND);

    const _: () = assert!(!Probe::<ArcMutexReader<RcReader>>::IS_SEND);
    const _: () = assert!(!Probe::<OwnedReader<RcReader>>::IS_SEND);
}
