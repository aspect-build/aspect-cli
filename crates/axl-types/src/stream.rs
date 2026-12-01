use anyhow::anyhow;
use starlark::values::Heap;

use std::borrow::Cow;
use std::cell::RefCell;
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
    ChildStderr(#[allocative(skip)] Arc<Mutex<RefCell<ChildPipe<ChildStderr>>>>),
    ChildStdout(#[allocative(skip)] Arc<Mutex<RefCell<ChildPipe<ChildStdout>>>>),
    /// The read end of a pipe of the runtime's own (a bridge's), closed
    /// once its poller reads its end, as a child's output pipe is.
    Pipe(#[allocative(skip)] Arc<Mutex<RefCell<ChildPipe<std::io::PipeReader>>>>),
    File(#[allocative(skip)] Arc<Mutex<std::fs::File>>),
}

#[derive(Debug, ProvidesStaticType, Dupe, Clone, NoSerialize, Allocative)]
pub enum Writable {
    ChildStdin(#[allocative(skip)] Arc<Mutex<RefCell<Option<ChildStdin>>>>),
    /// The process's stdout, and whether it may carry ANSI color.
    Stdout(
        #[allocative(skip)] Arc<Mutex<RefCell<Option<Stdout>>>>,
        bool,
    ),
    /// The process's stderr, and whether it may carry ANSI color.
    Stderr(
        #[allocative(skip)] Arc<Mutex<RefCell<Option<Stderr>>>>,
        bool,
    ),
    File(#[allocative(skip)] Arc<Mutex<Option<std::fs::File>>>),
}

impl Display for Readable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdin(_) => write!(f, "stream<stdin>"),
            Self::ChildStderr(_) => write!(f, "stream<child_stderr>"),
            Self::ChildStdout(_) => write!(f, "stream<child_stdout>"),
            Self::Pipe(_) => write!(f, "stream<pipe>"),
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
        Self::ChildStderr(Arc::new(Mutex::new(RefCell::new(ChildPipe(Some(stderr))))))
    }
}

impl From<std::io::PipeReader> for Readable {
    fn from(pipe: std::io::PipeReader) -> Self {
        Self::Pipe(Arc::new(Mutex::new(RefCell::new(ChildPipe(Some(pipe))))))
    }
}

impl From<ChildStdout> for Readable {
    fn from(stdout: ChildStdout) -> Self {
        Self::ChildStdout(Arc::new(Mutex::new(RefCell::new(ChildPipe(Some(stdout))))))
    }
}

impl From<ChildStdin> for Writable {
    fn from(stdin: ChildStdin) -> Self {
        Self::ChildStdin(Arc::new(Mutex::new(RefCell::new(Some(stdin)))))
    }
}

impl Writable {
    /// The process's stdout. `color` is whether it may carry ANSI color, as
    /// the runtime decides it; the stream reports it as `color`.
    pub fn stdout(stdout: Stdout, color: bool) -> Self {
        Self::Stdout(Arc::new(Mutex::new(RefCell::new(Some(stdout)))), color)
    }

    /// The process's stderr. `color` is whether it may carry ANSI color, as
    /// the runtime decides it; the stream reports it as `color`.
    pub fn stderr(stderr: Stderr, color: bool) -> Self {
        Self::Stderr(Arc::new(Mutex::new(RefCell::new(Some(stderr)))), color)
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

struct StdinReader(Arc<StdinSource>);

impl Read for StdinReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        (&*self.0).read(buf)
    }
}

unsafe impl Send for StdinReader {}

struct ArcMutexRefCellReader<T: Read>(Arc<Mutex<RefCell<T>>>);

impl<T: Read> Read for ArcMutexRefCellReader<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().borrow_mut().read(buf)
    }
}

unsafe impl<T: Read> Send for ArcMutexRefCellReader<T> {}

struct ArcMutexReader<T: Read>(Arc<Mutex<T>>);

impl<T: Read> Read for ArcMutexReader<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().read(buf)
    }
}

unsafe impl<T: Read> Send for ArcMutexReader<T> {}

struct OwnedReader<T: Read>(T);

impl<T: Read> Read for OwnedReader<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

unsafe impl<T: Read> Send for OwnedReader<T> {}

impl Readable {
    /// This stream as a reader of its own: a child's pipe taken out of the
    /// stream (which then reads as ended), so it is closed once the reader
    /// is dropped; any other stream shared, as [`Self::to_boxed_read`].
    fn take_boxed_read(&self) -> Box<dyn Read + Send> {
        match self {
            Readable::ChildStdout(arc) => {
                let pipe = arc.lock().unwrap().borrow_mut().0.take();
                Box::new(OwnedReader(ChildPipe(pipe)))
            }
            Readable::ChildStderr(arc) => {
                let pipe = arc.lock().unwrap().borrow_mut().0.take();
                Box::new(OwnedReader(ChildPipe(pipe)))
            }
            Readable::Pipe(arc) => {
                let pipe = arc.lock().unwrap().borrow_mut().0.take();
                Box::new(OwnedReader(ChildPipe(pipe)))
            }
            _ => self.to_boxed_read(),
        }
    }

    /// Produce a boxed `Read + Send` from this `Readable`.
    pub fn to_boxed_read(&self) -> Box<dyn Read + Send> {
        match self {
            Readable::Stdin(arc) => Box::new(StdinReader(arc.clone())),
            Readable::ChildStdout(arc) => Box::new(ArcMutexRefCellReader(arc.clone())),
            Readable::ChildStderr(arc) => Box::new(ArcMutexRefCellReader(arc.clone())),
            Readable::Pipe(arc) => Box::new(ArcMutexRefCellReader(arc.clone())),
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
/// as [`overlong`] instead.
const MAX_POLLED_LINE: usize = 16 << 20;

/// What a [`LinePoller`] gives for a line longer than [`MAX_POLLED_LINE`],
/// `bytes` long without its end: `{"t": "overlong", "bytes": N}`, rather
/// than a part of it that a reader decoding each line would fail on, so a
/// bridge's reader can tell a message was lost and how big it was.
fn overlong(bytes: usize) -> String {
    format!(r#"{{"t": "overlong", "bytes": {bytes}}}"#)
}

/// The most lines a [`LinePoller`] holds unpolled: past them its thread
/// waits, and so does the writer, on a full pipe, so a stream written
/// faster than it is polled holds no more than these in memory.
const MAX_UNPOLLED_LINES: usize = 4096;

/// A stream's lines, read on a thread of their own as they come, for a
/// caller that cannot wait on them (a full screen polling a child process's
/// output between frames): `poll()` takes those read so far, at most
/// [`MAX_UNPOLLED_LINES`] ahead of it.
#[derive(Debug, derive_more::Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.io.LinePoller>")]
pub struct LinePoller {
    #[allocative(skip)]
    lines: Mutex<std::sync::mpsc::Receiver<Option<String>>>,
    #[allocative(skip)]
    ended: std::sync::atomic::AtomicBool,
}

starlark_simple_value!(LinePoller);

impl LinePoller {
    /// Drop the receiver, so the reading thread throws the rest of the
    /// stream away, and read as ended: `close()`.
    fn close(&self) {
        *self.lines.lock().unwrap() = std::sync::mpsc::channel().1;
        self.ended.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Read `reader` on a new thread until it ends, line by line.
    pub fn spawn(mut reader: Box<dyn Read + Send>) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(MAX_UNPOLLED_LINES);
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
                        overlong(line.len() + std::mem::take(over))
                    } else {
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        String::from_utf8_lossy(line).into_owned()
                    };
                    line.clear();
                    tx.send(Some(text)).is_ok()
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
    /// never waits. A line longer than 16 MiB is not kept: in its place
    /// comes `{"t": "overlong", "bytes": N}`, N its length in bytes.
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
                Ok(Some(line)) => out.push(line),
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
            Readable::ChildStderr(_) => false,
            Readable::Pipe(_) => false,
            Readable::ChildStdout(_) => false,
            Readable::File(_) => false,
        })
    }

    /// Read this stream's lines on a thread of their own, as they come, for
    /// a caller that cannot wait on them: the `std.io.LinePoller`'s
    /// `poll()` takes those read so far. Not for stdin, which a screen's
    /// keys read. A child's output is the poller's from then on: the stream
    /// reads as ended, and the pipe is closed once the poller's thread
    /// reads its end (after `close()` too, the rest thrown away).
    fn poller<'v>(this: values::Value) -> anyhow::Result<LinePoller> {
        let io = this.downcast_ref_err::<Readable>().into_anyhow_result()?;
        if matches!(&*io, Readable::Stdin(_)) {
            return Err(anyhow!("stdin cannot be polled; a screen reads its keys"));
        }
        Ok(LinePoller::spawn(io.take_boxed_read())?)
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
                Readable::ChildStderr(stderr) => {
                    stderr.lock().unwrap().borrow_mut().read_to_end(&mut buf)?;
                }
                Readable::Pipe(pipe) => {
                    pipe.lock().unwrap().borrow_mut().read_to_end(&mut buf)?;
                }
                Readable::ChildStdout(stdout) => {
                    stdout.lock().unwrap().borrow_mut().read_to_end(&mut buf)?;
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
                Readable::ChildStderr(stderr) => {
                    stderr.lock().unwrap().borrow_mut().read(&mut buf)?
                }
                Readable::Pipe(pipe) => pipe.lock().unwrap().borrow_mut().read(&mut buf)?,
                Readable::ChildStdout(stdout) => {
                    stdout.lock().unwrap().borrow_mut().read(&mut buf)?
                }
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
            Readable::ChildStderr(stderr) => stderr
                .lock()
                .unwrap()
                .borrow_mut()
                .read_to_string(&mut buf)?,
            Readable::Pipe(pipe) => pipe.lock().unwrap().borrow_mut().read_to_string(&mut buf)?,
            Readable::ChildStdout(stdout) => stdout
                .lock()
                .unwrap()
                .borrow_mut()
                .read_to_string(&mut buf)?,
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
                let borrowed = guard.borrow();
                borrowed.as_ref().map(|s| s.is_terminal()).unwrap_or(false)
            }
            Writable::Stderr(err, _) => {
                let guard = err.lock().unwrap();
                let borrowed = guard.borrow();
                borrowed.as_ref().map(|s| s.is_terminal()).unwrap_or(false)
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
    /// CI). Never on any other stream (files, a child's stdin).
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
                let guard = stdin.lock().unwrap();
                let mut borrowed = guard.borrow_mut();
                let inner = borrowed
                    .as_mut()
                    .ok_or_else(|| anyhow!("stream is closed"))?;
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
                let guard = stdout.lock().unwrap();
                let mut borrowed = guard.borrow_mut();
                let inner = borrowed
                    .as_mut()
                    .ok_or_else(|| anyhow!("stream is closed"))?;
                write_std_stream(1, || inner.lock(), data, copy)
            }
            Writable::Stderr(stderr, _) => {
                let guard = stderr.lock().unwrap();
                let mut borrowed = guard.borrow_mut();
                let inner = borrowed
                    .as_mut()
                    .ok_or_else(|| anyhow!("stream is closed"))?;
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
                let guard = stdin.lock().unwrap();
                let mut borrowed = guard.borrow_mut();
                if let Some(inner) = borrowed.as_mut() {
                    inner.flush()?;
                }
            }
            Writable::Stdout(stdout, _) => {
                let guard = stdout.lock().unwrap();
                let mut borrowed = guard.borrow_mut();
                if let Some(inner) = borrowed.as_mut() {
                    let _turn = crate::terminal::turn(1);
                    ignore_broken_pipe(inner.lock().flush())?;
                }
            }
            Writable::Stderr(stderr, _) => {
                let guard = stderr.lock().unwrap();
                let mut borrowed = guard.borrow_mut();
                if let Some(inner) = borrowed.as_mut() {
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
                    .borrow_mut()
                    .take()
                    .ok_or_else(|| anyhow!("stream is already closed"))?;
            }
            Writable::Stdout(stdout, _) => {
                stdout
                    .lock()
                    .unwrap()
                    .borrow_mut()
                    .take()
                    .ok_or_else(|| anyhow!("stream is already closed"))?;
            }
            Writable::Stderr(stderr, _) => {
                stderr
                    .lock()
                    .unwrap()
                    .borrow_mut()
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

    /// A line past the cap comes as the marker naming its length, and the
    /// lines around it as they were.
    #[test]
    fn an_overlong_line_comes_as_a_marker() {
        let mut stream = b"before\n".to_vec();
        stream.extend(std::iter::repeat_n(b'x', MAX_POLLED_LINE + 5));
        stream.extend_from_slice(b"\nafter\n");
        stream.extend(std::iter::repeat_n(b'y', MAX_POLLED_LINE + 1));
        let poller = LinePoller::spawn(Box::new(std::io::Cursor::new(stream))).unwrap();
        let rx = poller.lines.lock().unwrap();
        let got: Vec<String> = std::iter::from_fn(|| {
            rx.recv_timeout(std::time::Duration::from_secs(10))
                .ok()
                .flatten()
        })
        .collect();
        assert_eq!(
            got,
            vec![
                "before".to_string(),
                overlong(MAX_POLLED_LINE + 5),
                "after".to_string(),
                overlong(MAX_POLLED_LINE + 1),
            ]
        );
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
        let poller = LinePoller::spawn(Box::new(Endless(reads.clone()))).unwrap();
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
