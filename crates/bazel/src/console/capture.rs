//! The fd a captured bazel client gets as its stderr.
//!
//! [`open`] returns the child's end as a [`Stdio`] and the parent's read end
//! as a [`File`] for [`crate::stream::fd::Fd`]. Every fd is made `CLOEXEC`, so
//! a concurrent spawn on another thread does not inherit a write end; a leaked
//! writer would hold off EOF. `Command` clears the flag on the child's own
//! fd 2 when it installs it. Where the flag can only be set after the fd is
//! created (macOS pipes, every `openpty`), a spawn in between can still
//! inherit it; that costs the quiet window [`crate::stream::fd`] waits before
//! ending the stream, not a hang.
//!
//! The parent keeps no copy of a pipe's write end: the [`Stdio`] lives in the
//! `Command` until that is dropped, so EOF arrives once the child has exited
//! and the `Command` is gone.
//!
//! A PTY's slave it does keep a copy of ([`Capture::hold`]): on macOS, once
//! the last fd on the slave closes, what nobody has read yet survives well
//! under a second before the master reads EOF, so a forwarder running behind
//! (a held line, a slow terminal) would lose the end of the console. Its
//! reader drops the copy once the client has ended and it has read everything
//! ([`crate::stream::fd::Fd::holding`]).
//!
//! A PTY is sized as the terminal is when it opens. One sized by the screen
//! size a bridged child was given ([`set_screen_size`]) follows that size
//! from then on ([`follow_screen_size`]): resized with it, its client told with
//! SIGWINCH, so Bazel's lines from then on take the new width.
//!
//! # Stdout on the same file
//!
//! Bazel writes action and test output to its stdout, and the message above
//! it (`INFO: From Testing …:`) to stderr. Were stdout to go to its
//! destination directly while stderr takes the detour through the capture,
//! the output could arrive before its header, and under a PTY one of curses'
//! erases could arrive after a stdout line and wipe it (the test summary,
//! say). [`open_with_stdout`] therefore gives the child the capture as its
//! stdout too, so both are one ordered stream, for a caller whose stdout and
//! stderr are the same file: one terminal, or one pipe after `2>&1`.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

use nix::fcntl::{FcntlArg, FdFlag, fcntl};

use super::Mode;

/// Allocate the capture for `mode`: `(child stderr, parent read end)`. A PTY
/// that cannot be allocated falls back to a pipe; bazel, told it has a
/// terminal, then writes its curses UI into the pipe, which goes through the
/// stages like any other.
pub fn open(mode: Mode) -> io::Result<(Stdio, File)> {
    let (writer, reader) = open_fds(mode)?;
    Ok((Stdio::from(writer), File::from(reader)))
}

/// A capture for one child.
pub struct Capture {
    /// The child's stderr.
    pub stderr: Stdio,
    /// The child's stdout too, when asked for.
    pub stdout: Option<Stdio>,
    /// The parent's read end.
    pub reader: File,
    /// For a PTY, the parent's own copy of the slave, for the reader to hold
    /// until it has read everything (see the module docs).
    pub hold: Option<OwnedFd>,
    /// Whether it is a PTY sized by the screen size ([`set_screen_size`]),
    /// which it is then to follow ([`follow_screen_size`]).
    pub screen_sized: bool,
}

/// [`open`], plus the same capture as the child's stdout when `stdout` asks
/// for it. Only for a caller whose stdout and stderr are the same file, since
/// what the capture reads is forwarded to stderr.
pub fn open_with_stdout(mode: Mode, stdout: bool) -> io::Result<Capture> {
    let (writer, reader, opened) = open_fds_kind(mode)?;
    let child_stdout = match stdout {
        true => Some(Stdio::from(writer.try_clone()?)),
        false => None,
    };
    let hold = match opened {
        Opened::Pty | Opened::ScreenPty => Some(writer.try_clone()?),
        Opened::Pipe => None,
    };
    Ok(Capture {
        stderr: Stdio::from(writer),
        stdout: child_stdout,
        reader: File::from(reader),
        hold,
        screen_sized: opened == Opened::ScreenPty,
    })
}

/// Whether this process's stdout and stderr are one and the same file (a
/// terminal, or one pipe after `2>&1`), so a capture may take both and keep
/// them in the order bazel wrote them. So they are while a feature's full
/// screen captures both into one feed ([`STDERR_CAPTURED`]): its console
/// shows them in that order.
pub fn stdout_is_stderrs_file() -> bool {
    if STDERR_CAPTURED.load(std::sync::atomic::Ordering::SeqCst) {
        return true;
    }
    let (out, err) = (io::stdout(), io::stderr());
    match (
        nix::sys::stat::fstat(out.as_fd()),
        nix::sys::stat::fstat(err.as_fd()),
    ) {
        (Ok(a), Ok(b)) => a.st_dev == b.st_dev && a.st_ino == b.st_ino,
        _ => false,
    }
}

/// [`open`] as `(write end, read end)`.
fn open_fds(mode: Mode) -> io::Result<(OwnedFd, OwnedFd)> {
    open_fds_kind(mode).map(|(w, r, _)| (w, r))
}

/// What [`open_fds_kind`] opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened {
    Pipe,
    /// A PTY sized as the terminal is.
    Pty,
    /// A PTY sized by the screen size ([`set_screen_size`]).
    ScreenPty,
}

/// [`open_fds`], and what it opened.
fn open_fds_kind(mode: Mode) -> io::Result<(OwnedFd, OwnedFd, Opened)> {
    match mode {
        Mode::Pipe => open_pipe().map(|(w, r)| (w, r, Opened::Pipe)),
        Mode::Pty => open_pty().or_else(|e| {
            tracing::debug!("PTY capture unavailable ({e}); falling back to a pipe");
            open_pipe().map(|(w, r)| (w, r, Opened::Pipe))
        }),
    }
}

fn open_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (reader, writer) = io::pipe()?;
    Ok((writer.into(), reader.into()))
}

/// The slave becomes the child's stderr and the master is read. The slave's
/// window size is the terminal's ([`pty_size`]) so bazel wraps at its
/// width. Only one sized by the screen size is resized later
/// ([`follow_screen_size`]).
fn open_pty() -> io::Result<(OwnedFd, OwnedFd, Opened)> {
    let size = pty_size();
    let pty = nix::pty::openpty(size.map(|(ws, _)| ws).as_ref(), None)?;
    set_cloexec(&pty.master)?;
    set_cloexec(&pty.slave)?;
    let opened = match size {
        Some((_, true)) => Opened::ScreenPty,
        _ => Opened::Pty,
    };
    Ok((pty.slave, pty.master, opened))
}

fn set_cloexec(fd: &impl AsFd) -> io::Result<()> {
    let flags = FdFlag::from_bits_truncate(fcntl(fd.as_fd(), FcntlArg::F_GETFD)?);
    fcntl(fd.as_fd(), FcntlArg::F_SETFD(flags | FdFlag::FD_CLOEXEC))?;
    Ok(())
}

/// Set while a feature's full screen has stderr captured, so bazel's stdout
/// shares its console's capture ([`stdout_is_stderrs_file`]).
static STDERR_CAPTURED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether stderr is captured by a feature's full screen: see
/// [`STDERR_CAPTURED`].
pub fn set_stderr_captured(captured: bool) {
    STDERR_CAPTURED.store(captured, std::sync::atomic::Ordering::SeqCst);
}

/// The window size of the terminal `fd` is, by `TIOCGWINSZ`; `None` when it
/// is not one.
pub fn window_size(fd: std::os::fd::RawFd) -> Option<libc::winsize> {
    // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, which
    // points at a valid zeroed slot; the return code is checked.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    (unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0).then_some(ws)
}

/// The window size a PTY opened now gets, and whether it is the screen
/// size: stderr's, or, when stderr is not a terminal (a feature's full
/// screen has it captured, or it was redirected, as a child a full screen
/// runs has it), the controlling terminal's, else, with none (a child in a
/// session of its own), the screen size ([`set_screen_size`]) or `COLUMNS`
/// and `LINES`'s; `None` without any.
fn pty_size() -> Option<(nix::pty::Winsize, bool)> {
    use std::io::IsTerminal;
    use std::os::fd::AsRawFd;
    let stderr = io::stderr();
    let tty = (!stderr.is_terminal())
        .then(|| std::fs::File::open("/dev/tty").ok())
        .flatten();
    if tty.is_none() && !stderr.is_terminal() {
        return match SCREEN.size() {
            Some((cols, rows)) => Some((winsize(cols, rows), true)),
            None => size_from_env().map(|ws| (ws, false)),
        };
    }
    let fd = tty.as_ref().map_or(stderr.as_raw_fd(), |t| t.as_raw_fd());
    let ws = window_size(fd)?;
    Some((
        nix::pty::Winsize {
            ws_row: ws.ws_row,
            ws_col: ws.ws_col,
            ws_xpixel: ws.ws_xpixel,
            ws_ypixel: ws.ws_ypixel,
        },
        false,
    ))
}

/// Whether a PTY opened now would have a size ([`pty_size`]): a terminal to
/// take it from, [`set_screen_size`]'s, or `COLUMNS` and `LINES`.
pub fn has_terminal_size() -> bool {
    pty_size().is_some_and(|(ws, _)| ws.ws_col > 0 && ws.ws_row > 0)
}

/// The screen size this process was given for its consoles alone, and the
/// PTYs following it ([`set_screen_size`]).
static SCREEN: Screen = Screen::new();

/// A screen size and the PTYs following it.
struct Screen {
    /// Columns and rows, once given.
    size: Mutex<Option<(u16, u16)>>,
    /// Every PTY following it, for as long as its [`ScreenFollower`] lives.
    /// Locked before `size` where both are.
    followers: Mutex<Vec<Weak<ScreenPty>>>,
}

/// How a PTY's client is told of a resize, given its pid:
/// [`signal_resize`], or a test's stand-in.
type Notify = fn(u32);

impl Screen {
    const fn new() -> Screen {
        Screen {
            size: Mutex::new(None),
            followers: Mutex::new(Vec::new()),
        }
    }

    fn size(&self) -> Option<(u16, u16)> {
        *self.size.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Take `cols` by `rows`, and resize every PTY following it to the
    /// size as it is by then, outside the lock: telling a client lists the
    /// processes below it, which a follower starting meanwhile must not
    /// wait for.
    fn set(&self, cols: u16, rows: u16) {
        let followers: Vec<Arc<ScreenPty>> = {
            let mut followers = self.followers.lock().unwrap_or_else(|p| p.into_inner());
            *self.size.lock().unwrap_or_else(|p| p.into_inner()) = Some((cols, rows));
            followers.retain(|f| f.strong_count() > 0);
            followers.iter().filter_map(Weak::upgrade).collect()
        };
        let Some((cols, rows)) = self.size() else {
            return;
        };
        for pty in followers {
            pty.resize(cols, rows);
        }
    }

    /// Have the PTY whose master is `master` follow this size, its client
    /// told by `notify`: see [`follow_screen_size`].
    fn follow(
        &self,
        master: &File,
        gone: Arc<AtomicBool>,
        notify: Notify,
    ) -> io::Result<ScreenFollower> {
        let pty = Arc::new(ScreenPty {
            master: master.as_fd().try_clone_to_owned()?,
            client: AtomicU32::new(0),
            resized: AtomicBool::new(false),
            gone,
            notify,
        });
        let mut followers = self.followers.lock().unwrap_or_else(|p| p.into_inner());
        followers.retain(|f| f.strong_count() > 0);
        if let Some((cols, rows)) = self.size() {
            // No client yet to tell: nothing below it to list.
            pty.resize(cols, rows);
        }
        followers.push(Arc::downgrade(&pty));
        Ok(ScreenFollower(pty))
    }
}

/// A PTY following the screen size.
#[derive(Debug)]
struct ScreenPty {
    /// A copy of its master, to resize it by.
    master: OwnedFd,
    /// Its client's pid, 0 until it started
    /// ([`ScreenFollower::client_started`]).
    client: AtomicU32,
    /// Set once it was resized: a client that starts after that is told
    /// as it starts.
    resized: AtomicBool,
    /// Set once its client is reaped, when its pid may be another
    /// process's: it is then told nothing more.
    gone: Arc<AtomicBool>,
    /// How its client is told.
    notify: Notify,
}

impl ScreenPty {
    /// Resize it to `cols` by `rows`, where it is not that size already,
    /// and tell its client.
    fn resize(&self, cols: u16, rows: u16) {
        use std::os::fd::AsRawFd;
        let fd = self.master.as_raw_fd();
        if window_size(fd).is_some_and(|ws| ws.ws_col == cols && ws.ws_row == rows) {
            return;
        }
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads one `winsize` through the pointer, which
        // points at a valid one; the return code is checked.
        if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) } != 0 {
            tracing::debug!(
                "cannot resize a console's PTY to {cols}x{rows}: {}",
                io::Error::last_os_error()
            );
            return;
        }
        // Set before the pid is read, as `client_started` stores the pid
        // before it reads this: one of the two, or both, tells the client.
        self.resized.store(true, Ordering::SeqCst);
        self.signal_resize(self.client.load(Ordering::SeqCst));
    }

    /// Tell `client` of a resize, unless it is 0 or gone.
    fn signal_resize(&self, client: u32) {
        if client != 0 && !self.gone.load(Ordering::SeqCst) {
            (self.notify)(client);
        }
    }
}

/// SIGWINCH to `client` and the processes below it.
fn signal_resize(client: u32) {
    crate::process::signal::window_changed(crate::process::signal::Target::Tree(client));
}

/// A PTY following the screen size ([`follow_screen_size`]) for as long as
/// this lives: once it is dropped, its copy of the master is closed and the
/// PTY is resized no more.
#[derive(Debug)]
pub struct ScreenFollower(Arc<ScreenPty>);

impl ScreenFollower {
    /// Its client started as `pid`: told of every later resize, and of one
    /// since the PTY opened, as it may have read the size before it. Bazel's
    /// client may still miss one made while it starts: it reads its width
    /// as it parses its options, installs its SIGWINCH handler only once it
    /// has connected to its server, and then reads the width afresh as the
    /// one it last sent, so a resize between the two is neither signalled
    /// to it nor sent on, and its build keeps the width it started with.
    pub fn client_started(&self, pid: u32) {
        self.0.client.store(pid, Ordering::SeqCst);
        if self.0.resized.load(Ordering::SeqCst) {
            self.0.signal_resize(pid);
        }
    }
}

/// Size every console's PTY `cols` by `rows` where there is no terminal to
/// take it from, in place of `COLUMNS` and `LINES`: for a bridged child,
/// told the size of the screen it is shown in apart from its environment,
/// so what it starts does not get it. Called again as that screen is
/// resized: every PTY following it ([`follow_screen_size`]) takes the new
/// size.
pub fn set_screen_size(cols: u16, rows: u16) {
    if cols > 0 && rows > 0 {
        SCREEN.set(cols, rows);
    }
}

/// Have a PTY sized by the screen size ([`Capture::screen_sized`]), whose
/// master is `master`, follow that size while the [`ScreenFollower`] this
/// gives lives: each later [`set_screen_size`] resizes it and, once its
/// client started ([`ScreenFollower::client_started`]) and until `gone` is
/// set, sends SIGWINCH to the client and the processes below it (the real
/// client behind bazelisk or a wrapper), as a terminal's resize reaches its
/// foreground job. Bazel's client reads its new width then and passes it to
/// its server, so the lines it writes from then on take it; one made while
/// the client starts it can miss (see [`ScreenFollower::client_started`]).
/// A process below the client that left the PTY gets the signal too, which
/// it ignores unless it asked for it. A size set since the PTY opened is
/// taken at once.
pub fn follow_screen_size(master: &File, gone: Arc<AtomicBool>) -> io::Result<ScreenFollower> {
    SCREEN.follow(master, gone, signal_resize)
}

/// A window size of `cols` by `rows`.
fn winsize(cols: u16, rows: u16) -> nix::pty::Winsize {
    nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// `COLUMNS` and `LINES`, as a program run with no terminal of its own (a
/// full screen's child) is told its parent's.
fn size_from_env() -> Option<nix::pty::Winsize> {
    let var = |name| {
        std::env::var(name)
            .ok()?
            .parse::<u16>()
            .ok()
            .filter(|n| *n > 0)
    };
    Some(winsize(var("COLUMNS")?, var("LINES")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::forward::Forwarder;
    use crate::stream::Gate;
    use crate::stream::fd::Fd;
    use crate::testing::SharedSink;
    use std::process::Command;
    use std::time::Duration;

    /// Spawn `script` with the captured fd as its stderr, forward it to a
    /// sink, and return what arrived once the stream ends: at EOF, or `quiet`
    /// after the child exits if something else still holds the write end
    /// (another test's spawn can, through the window the module docs
    /// describe).
    fn round_trip(mode: Mode, script: &str, quiet: Duration) -> String {
        let Capture {
            stderr: child_stderr,
            reader,
            hold,
            ..
        } = open_with_stdout(mode, false).expect("open capture");
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(child_stderr)
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        let mut gate = Gate::new(move || !crate::process::is_pid_alive(pid));
        gate.quiet = quiet;
        // Held as production holds it, so a writer the child left behind
        // still ends the stream by the gate's rules.
        let mut fd = Fd::follow(reader, gate).expect("follow");
        if let Some(hold) = hold {
            fd = fd.holding(hold);
        }
        let sink = SharedSink::default();
        let mut forwarder = Forwarder::spawn(Box::new(fd), Box::new(sink.clone()), vec![]).unwrap();
        child.wait().expect("child wait");
        forwarder.join().expect("forwarder join");
        sink.text()
    }

    #[test]
    fn pipe_round_trip() {
        let out = round_trip(
            Mode::Pipe,
            "printf 'err 1\\nerr 2\\n' 1>&2",
            Duration::from_secs(2),
        );
        assert_eq!(out, "err 1\nerr 2\n");
    }

    /// A capture that is the child's stdout too keeps both streams in the
    /// order they were written.
    fn takes_stdout_in_order(mode: Mode) {
        let Capture {
            stderr,
            stdout,
            reader,
            ..
        } = open_with_stdout(mode, true).unwrap();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("printf 'err 1\\n' 1>&2; printf 'out 1\\n'; printf 'err 2\\n' 1>&2")
            .stdin(Stdio::null())
            .stdout(stdout.expect("the capture takes stdout"))
            .stderr(stderr)
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut gate = Gate::new(move || !crate::process::is_pid_alive(pid));
        gate.quiet = Duration::from_secs(2);
        let sink = SharedSink::default();
        let mut forwarder = Forwarder::spawn(
            Box::new(Fd::follow(reader, gate).unwrap()),
            Box::new(sink.clone()),
            vec![],
        )
        .unwrap();
        child.wait().unwrap();
        forwarder.join().unwrap();
        assert_eq!(sink.text().replace("\r\n", "\n"), "err 1\nout 1\nerr 2\n");
        assert!(open_with_stdout(mode, false).unwrap().stdout.is_none());
    }

    #[test]
    fn a_pty_takes_stdout_in_order() {
        takes_stdout_in_order(Mode::Pty);
    }

    #[test]
    fn a_pipe_takes_stdout_in_order() {
        takes_stdout_in_order(Mode::Pipe);
    }

    /// A forwarder that falls behind still gets everything the child wrote
    /// before it exited, PTY included (see the module docs on the slave).
    fn a_lagging_forwarder_loses_nothing(mode: Mode) {
        struct Slow(bool);
        impl crate::console::forward::LineProcessor for Slow {
            fn process(&mut self, record: &[u8]) -> Option<Vec<u8>> {
                if !std::mem::replace(&mut self.0, true) {
                    std::thread::sleep(Duration::from_millis(1500));
                }
                Some(record.to_vec())
            }
        }
        let capture = open_with_stdout(mode, false).unwrap();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("i=0; while [ $i -lt 50 ]; do echo line $i 1>&2; i=$((i+1)); done; echo LAST 1>&2")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(capture.stderr)
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut gate = Gate::new(move || !crate::process::is_pid_alive(pid));
        gate.quiet = Duration::from_secs(2);
        let mut fd = Fd::follow(capture.reader, gate).unwrap();
        if let Some(hold) = capture.hold {
            fd = fd.holding(hold);
        }
        let sink = SharedSink::default();
        let mut forwarder = Forwarder::spawn(
            Box::new(fd),
            Box::new(sink.clone()),
            vec![Box::new(Slow(false))],
        )
        .unwrap();
        child.wait().unwrap();
        forwarder.join().unwrap();
        let out = sink.text();
        assert_eq!(out.matches("line ").count(), 50, "{mode:?}: {out}");
        assert!(out.contains("LAST"), "{mode:?}: {out}");
    }

    #[test]
    fn a_lagging_pipe_forwarder_loses_nothing() {
        a_lagging_forwarder_loses_nothing(Mode::Pipe);
    }

    #[test]
    fn a_lagging_pty_forwarder_loses_nothing() {
        a_lagging_forwarder_loses_nothing(Mode::Pty);
    }

    #[test]
    fn pty_round_trip() {
        // The PTY's line discipline turns `\n` into `\r\n`.
        let out = round_trip(
            Mode::Pty,
            "printf 'err 1\\nerr 2\\n' 1>&2",
            Duration::from_secs(2),
        );
        assert_eq!(out.replace("\r\n", "\n"), "err 1\nerr 2\n");
    }

    /// A background process the child leaves holding stderr must not keep the
    /// forwarder (and so `build.wait()`) running: the stream ends one quiet
    /// window after the child exits.
    fn outliving_writer_is_cut_off(mode: Mode) {
        let start = std::time::Instant::now();
        let out = round_trip(
            mode,
            "printf 'done\\n' 1>&2; sleep 2 &",
            Duration::from_millis(200),
        );
        assert!(out.contains("done"), "missing forwarded output in {out:?}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn pipe_outliving_writer_is_cut_off() {
        outliving_writer_is_cut_off(Mode::Pipe);
    }

    #[test]
    fn pty_outliving_writer_is_cut_off() {
        outliving_writer_is_cut_off(Mode::Pty);
    }

    /// Every fd of a capture is close-on-exec, so no spawn but the child's
    /// own (whose `Command` clears it on fd 2) inherits a write end.
    #[test]
    fn every_capture_fd_is_close_on_exec() {
        for mode in [Mode::Pipe, Mode::Pty] {
            let (writer, reader) = open_fds(mode).expect("open capture");
            for fd in [&writer, &reader] {
                let flags =
                    FdFlag::from_bits_truncate(fcntl(fd.as_fd(), FcntlArg::F_GETFD).unwrap());
                assert!(flags.contains(FdFlag::FD_CLOEXEC), "{mode:?}");
            }
        }
    }

    /// A client that exits 7 on a SIGWINCH, its handler in place.
    fn winch_client() -> std::process::Child {
        use std::io::BufRead;
        let mut client = Command::new("sh")
            .arg("-c")
            .arg("trap 'exit 7' WINCH; echo ready; while :; do sleep 0.02; done")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        let mut ready = String::new();
        std::io::BufReader::new(client.stdout.take().unwrap())
            .read_line(&mut ready)
            .expect("ready");
        client
    }

    /// `client`'s exit code, waited for at most 10s, else it is killed and
    /// the test fails.
    fn told(mut client: std::process::Child) -> Option<i32> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = client.try_wait().expect("try_wait") {
                return status.code();
            }
            if std::time::Instant::now() >= deadline {
                let _ = client.kill();
                let _ = client.wait();
                panic!("the client was never told");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A PTY of `cols` by `rows`, its master as a `File`.
    fn pty(cols: u16, rows: u16) -> (File, OwnedFd) {
        let pty = nix::pty::openpty(Some(&winsize(cols, rows)), None).expect("openpty");
        (File::from(pty.master), pty.slave)
    }

    /// The size of the terminal `fd` is, columns and rows.
    fn size_of(fd: &OwnedFd) -> (u16, u16) {
        use std::os::fd::AsRawFd;
        let ws = window_size(fd.as_raw_fd()).expect("a terminal");
        (ws.ws_col, ws.ws_row)
    }

    /// A screen size set later resizes the PTYs following it, which their
    /// slaves read too, and their clients are told (SIGWINCH).
    #[test]
    fn a_screen_size_set_resizes_its_followers_and_tells_their_clients() {
        let screen = Screen::new();
        let (master, slave) = pty(80, 24);
        let follower = screen
            .follow(&master, Arc::default(), signal_resize)
            .expect("follow");
        let client = winch_client();
        follower.client_started(client.id());
        screen.set(132, 40);
        assert_eq!(size_of(&slave), (132, 40));
        assert_eq!(told(client), Some(7));
    }

    /// A size set before a PTY starts following is taken at once.
    #[test]
    fn a_size_set_before_the_pty_follows_is_taken_at_once() {
        let screen = Screen::new();
        screen.set(100, 30);
        let (master, slave) = pty(80, 24);
        let _follower = screen
            .follow(&master, Arc::default(), signal_resize)
            .expect("follow");
        assert_eq!(size_of(&slave), (100, 30));
    }

    /// A resize before the client started (its pid not yet known) reaches
    /// it once it has.
    #[test]
    fn a_client_started_after_a_resize_is_told() {
        let screen = Screen::new();
        let (master, slave) = pty(80, 24);
        let follower = screen
            .follow(&master, Arc::default(), signal_resize)
            .expect("follow");
        screen.set(120, 40);
        assert_eq!(size_of(&slave), (120, 40));
        let client = winch_client();
        follower.client_started(client.id());
        assert_eq!(told(client), Some(7));
    }

    /// A follower dropped is let go: its copy of the master is closed and
    /// its PTY resized no more.
    #[test]
    fn a_dropped_follower_is_let_go() {
        let screen = Screen::new();
        let (master, slave) = pty(80, 24);
        let follower = screen
            .follow(&master, Arc::default(), signal_resize)
            .expect("follow");
        drop(follower);
        screen.set(120, 40);
        assert_eq!(size_of(&slave), (80, 24));
        assert!(screen.followers.lock().unwrap().is_empty());
    }

    static RACED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn count_raced(_client: u32) {
        RACED.fetch_add(1, Ordering::SeqCst);
    }

    /// A resize racing the client's start, both released at once, tells
    /// the client every time: before its pid is known, its start does.
    #[test]
    fn a_resize_racing_the_client_start_tells_it() {
        for i in 0..1000u16 {
            RACED.store(0, Ordering::SeqCst);
            let screen = Screen::new();
            let (master, _slave) = pty(80, 24);
            let follower = screen
                .follow(&master, Arc::default(), count_raced)
                .expect("follow");
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    screen.set(100 + i % 2, 30);
                });
                barrier.wait();
                follower.client_started(4242);
            });
            assert!(RACED.load(Ordering::SeqCst) >= 1, "iteration {i}: not told");
        }
    }

    static TOLD_GONE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn count_told_gone(_client: u32) {
        TOLD_GONE.fetch_add(1, Ordering::SeqCst);
    }

    /// A PTY whose client is gone is still resized, but its client, whose
    /// pid may be another process's by then, is told nothing.
    #[test]
    fn a_gone_client_is_not_told() {
        let screen = Screen::new();
        let (master, slave) = pty(80, 24);
        let gone = Arc::new(AtomicBool::new(false));
        let follower = screen
            .follow(&master, gone.clone(), count_told_gone)
            .expect("follow");
        follower.client_started(4242);
        gone.store(true, Ordering::SeqCst);
        screen.set(120, 40);
        assert_eq!(size_of(&slave), (120, 40));
        assert_eq!(TOLD_GONE.load(Ordering::SeqCst), 0);
    }
}
