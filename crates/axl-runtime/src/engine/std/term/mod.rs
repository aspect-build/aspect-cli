//! `std.term`: the terminal, for a feature that draws the whole screen.
//!
//! `ctx.std.term.take()` hands out the controlling terminal (`/dev/tty`) as a
//! [`Screen`]: the alternate screen, the cursor hidden, lines not wrapped (a
//! row too wide is cut at the edge, rather than scrolling the screen), keys
//! read one at a time without echo. Ctrl+C still interrupts, so the CLI's cancel path stays
//! the way out of a stuck screen, unless the feature reads it as a key
//! (`screen.interrupts(False)`, or `take(interrupts = False)` from the
//! start). The mouse is the terminal's (selection and
//! links its own) unless the feature takes it (`screen.mouse(True)`: the
//! wheel, and the left button's presses, drags and releases, as keys),
//! or asks for the wheel as arrow keys with the mouse still the terminal's
//! (`screen.wheel_keys(True)`). While it is held, nothing is drawn over
//! the screen: the CLI's own output (its lines, `print()`, diagnostics, the
//! AXL streams, the build console) is routed to it ([`capture::ROUTER`]),
//! and what else reaches fds 1 and 2 (a stray writer, a child that
//! inherited them) is captured. `release()` puts the terminal back and
//! writes them to the scrollback (the newest 8 MiB of each stream, or, given
//! back by the runtime, the task's `output.ansi` dumped), so what was printed
//! while the screen was up is not lost.
//!
//! One screen at a time, process-wide: a take waits for a release still
//! writing its screen's output to end. [`release_all`] restores a screen
//! still held when the CLI's run returns and on its forced exit; a panic
//! that ends the process releases it too (`install_panic_hook`), as does
//! a crash (`restore_terminal_after_crash`), and a build with frame hooks
//! whose hook or wait fails;
//! a process killed outright leaves the terminal as the screen had it
//! (`reset` fixes it). The replay writes stdout's capture, then stderr's, so
//! the order between the two is lost.
//!
//! A screen may be released to lend the terminal to a program
//! (`Command.run_with_terminal()`) and taken again after it. While the
//! program has it, whichever of fds 1 and 2 is the terminal is captured as
//! a screen's are ([`quiet_while_lent`]), so this process, in the
//! background then, never writes to the terminal; what it wrote is
//! written to the terminal once the program has ended. A take after a
//! release, and a resume, first put back the key modes a program killed
//! before it restored them leaves set ([`KEYS_RESET`]). From the first take
//! on, Ctrl+\ (SIGQUIT) does nothing to this process ([`ignore_quit`]).
//!
//! The `std.term` namespace holds what needs no terminal, for a module's
//! top level as much as a task: `dump_lines`, the dump's size, and `width`
//! and `fit`, which measure text in cells ([`register_globals`]).
//!
//! Here: the held screen, its Starlark `Term` and `Screen`, and taking,
//! suspending, resuming and releasing it; and, with no screen, a plain
//! run's background query ([`terminal_background`]). Beside it:
//! [`capture`] (fds 1 and 2 sent into pipes, their replay, the CLI output's
//! route), [`fd`] (raw descriptor helpers), [`keys`] (keys, the mouse and
//! pastes as `key()` names them), [`replies`] (the terminal's answers to
//! the screen's queries), [`plain`] (a plain run's background query),
//! [`dump`] (the task's output written to the scrollback),
//! [`crash`] (the terminal given back after a crash or a panic),
//! [`rows`] (a frame drawn as rows, only those that changed written) and
//! [`width`] (text in cells).

mod capture;
mod crash;
mod dump;
mod fd;
mod keys;
mod plain;
mod replies;
mod rows;
pub(crate) mod width;

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use allocative::Allocative;
use bazel::console::feed::{Drained, Feed, Source};
use derive_more::Display;
use nix::sys::termios::{self, InputFlags, LocalFlags, SetArg, SpecialCharacterIndices, Termios};
use starlark::StarlarkResultExt;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::list::UnpackList;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::{self, NoSerialize, ProvidesStaticType, ValueLike, starlark_value};

use capture::{
    Order, ROUTER, Redirect, SWITCH_WAIT, give_back_descriptors, mark_captured, same_file,
};
use crash::{crash_alternate, forget_for_crash, install_panic_hook, remember_for_crash};
use dump::{DUMP_LINES, dump_output_turned, dump_ready, older_lines_note, set_dump_mark};
use fd::{drain_output, hung_up, in_foreground, size_of, tty_readable};
use keys::{KEY_SLICE, Keys};
use replies::{
    BACKGROUND_WAIT, WHEEL, WHEEL_ASKED, WHEEL_KEYS_OFF, WHEEL_KEYS_ON, WHEEL_UNTOUCHED,
    WHEEL_WAS_OFF, WHEEL_WAS_ON, alternate_scroll, drop_answers_due, query_background,
    wheel_restore,
};
use rows::rows_bytes;
use width::{fit as fit_text, width as text_width};

pub use capture::route_cli_output;
pub(crate) use capture::{feed_screen, forwarding, write_std_unit};
pub use crash::restore_terminal_after_crash;
pub(crate) use fd::pipe_readable;

/// The screen held now, if any.
///
/// Lock order: [`capture::OUTPUT_ORDER`] before this. Under it, code also
/// takes the output targets' turns ([`axl_types::terminal`]), the crash
/// state's writers' lock, the router's, the output files' (the crash note,
/// `copy_std`), a feed's and a capture's `written` lock, and joins the
/// capture readers, which take only the last three. None of those is held
/// while this is waited on.
static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// [`HELD`] locked, recovering a poisoned lock: a panic under it leaves a
/// screen a later step can use, or none. A release that unwinds between
/// taking its screen out and restoring the modes leaves none held with the
/// terminal still in the screen's modes; its crash state, not yet
/// withdrawn, still restores them on a crash.
fn lock_held() -> MutexGuard<'static, Option<Held>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many releases have given their screen's terminal back and are still
/// writing what the screen captured, its dump and replays, with [`HELD`]
/// let go: a take waits for none to be ([`claim`]).
static RELEASING: AtomicUsize = AtomicUsize::new(0);

/// Signalled when the last release in progress ends ([`RELEASING`]);
/// waited on with [`HELD`].
static RELEASES_ENDED: Condvar = Condvar::new();

/// A release in progress ([`RELEASING`]), until dropped, however it ends.
struct Releasing;

impl Releasing {
    /// Begun under [`HELD`], once the screen is out of it and its terminal
    /// given back: a take sees the screen held or the release in progress.
    fn begin() -> Releasing {
        RELEASING.fetch_add(1, Ordering::SeqCst);
        Releasing
    }
}

impl Drop for Releasing {
    /// The last one signals [`RELEASES_ENDED`] once it has had [`HELD`]: a
    /// take that saw a release in progress is waiting by then, not about
    /// to. Waited on briefly, as this may run unwinding, or in the panic
    /// hook, with other locks held: a take that misses the signal looks
    /// again within its own [`LOCK_RETRY`].
    fn drop(&mut self) {
        if RELEASING.fetch_sub(1, Ordering::SeqCst) == 1 {
            drop(lock_until(&HELD, Instant::now() + LOCK_RETRY));
            RELEASES_ENDED.notify_all();
        }
    }
}

/// How long a wait for a lock held elsewhere sleeps between tries.
const LOCK_RETRY: Duration = Duration::from_millis(10);

/// `m` locked (a poisoned lock's guard too), tried until `deadline`; None
/// when another still holds it then. A deadline already past tries once.
fn lock_until<T>(m: &Mutex<T>, deadline: Instant) -> Option<MutexGuard<'_, T>> {
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

/// The generation the next `take()` gets.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// How long, in microseconds, `key(reading = True)` has waited for a key
/// in this process: a screen its caller says is up for its reader (a
/// finished screen held until it is left), never one that polls keys
/// while it works ([`reader_wait`]).
static READER_WAIT_US: AtomicU64 = AtomicU64::new(0);

/// How long the screen has waited for its reader so far in this process
/// (`key(reading = True)`): what a task's recorded duration and its closing
/// line leave out, as the difference from the task's start to its end.
pub fn reader_wait() -> Duration {
    Duration::from_micros(READER_WAIT_US.load(Ordering::Relaxed))
}

/// Counts a `key(reading = True)` wait into [`READER_WAIT_US`] as it ends,
/// however it returns.
struct ReaderWait(Option<Instant>);

impl Drop for ReaderWait {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            READER_WAIT_US.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }
}

struct Held {
    /// Which `take()` this is: a [`Screen`] acts only on its own.
    generation: u64,
    tty: File,
    saved_termios: Termios,
    /// The modes the screen reads keys in, `interrupts()`'s choice of ISIG
    /// among them, for a resume to set again.
    cbreak: Termios,
    /// The process's stdout and stderr, captured; None while suspended.
    stdout: Option<Redirect>,
    stderr: Option<Redirect>,
    /// The last frame written or drawn, drawn again on a resume at the
    /// size it was drawn at (`frame_size`).
    last_frame: LastFrame,
    frame_size: Option<(i32, i32)>,
    /// Whether the terminal shows `last_frame`'s rows as the last `draw()`
    /// left them, so the next draw writes only the rows that changed. A
    /// draw while the screen is given back, a draw whose write failed and
    /// a resume that did not draw the rows whole again ([`enter_and_redraw`])
    /// clear it; a `write()` or `alternate()` replaces the rows
    /// (`LastFrame::Text`), which a draw never diffs against.
    shows_last_rows: bool,
    /// When every row was last written: [`FULL_REDRAW_AFTER`] later, the
    /// next draw writes every row again.
    last_full_draw: Instant,
    /// Whether `mouse(True)` took the mouse, for a resume to take it again.
    mouse_on: bool,
    /// Whether the screen is drawn on the terminal's alternate screen
    /// (`take()`'s default, `alternate(True)`), else inline on the main
    /// screen, its scrollback the terminal's own (`take(alternate =
    /// False)`).
    alternate: bool,
    /// Given back for a prompt or an interactive child ([`suspend`]).
    suspended: bool,
    /// How many [`suspend`]s are outstanding: the last [`resume`] takes the
    /// screen back, so two interactive children at once share one suspend.
    suspends: usize,
    capture: Arc<Feed>,
    keys: Keys,
}

/// The size a held screen reports when its terminal does not say.
const FALLBACK_SIZE: (i32, i32) = (80, 24);

/// How long a screen drawn with `draw()` goes on writing only the rows
/// that changed before a draw writes every row again: what something
/// outside the screen changed on the terminal (a clear, a background job
/// or `wall` writing to it) is put right within this long while frames
/// are drawn. A screen that draws nothing writes nothing.
const FULL_REDRAW_AFTER: Duration = Duration::from_secs(5);

/// A screen's last frame ([`Held::last_frame`]).
enum LastFrame {
    /// Written whole (`write()`), as it was written.
    Text(Vec<u8>),
    /// Drawn as rows (`draw()`), from the screen's top line.
    Rows(Vec<String>),
}

impl LastFrame {
    /// The frame written whole on a screen `height` lines tall.
    fn full_bytes(&self, height: usize) -> Vec<u8> {
        match self {
            LastFrame::Text(text) => text.clone(),
            LastFrame::Rows(rows) => rows_bytes(None, rows, height),
        }
    }
}

/// The controlling terminal's size, held or not; None without one, or,
/// unheld, while this process is in the background.
pub fn terminal_size() -> Option<(i32, i32)> {
    if let Some(h) = lock_held().as_ref() {
        return size_of(h.tty.as_raw_fd());
    }
    File::open("/dev/tty")
        .ok()
        .filter(|tty| in_foreground(tty.as_raw_fd()))
        .and_then(|tty| size_of(tty.as_raw_fd()))
}

/// The controlling terminal's background as it answers now, with no screen
/// held, for a plain run's theme ([`crate::theme`]): asked as a take asks
/// ([`plain::ask`]), the modes back as they were before this returns. A
/// take later in the run reads what the theme learnt of it rather than
/// asking again ([`screen_background`]). None while a screen is held or
/// being taken (its lock is waited for only briefly: the theme's caller
/// holds the theme's lock, which a take takes under this one), when stdin
/// is not the controlling terminal with this process its foreground job,
/// or when the terminal does not say within [`BACKGROUND_WAIT`].
pub(crate) fn terminal_background() -> Option<aspect_theme::Appearance> {
    if !screen_free() || !in_foreground(0) {
        return None;
    }
    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let dark = plain::ask(&mut tty, BACKGROUND_WAIT)?;
    Some(if dark {
        aspect_theme::Appearance::Dark
    } else {
        aspect_theme::Appearance::Light
    })
}

/// Whether no screen is held, its lock waited for [`SCREEN_FREE_WAIT`] at
/// most: false while another thread holds it longer.
fn screen_free() -> bool {
    lock_until(&HELD, Instant::now() + SCREEN_FREE_WAIT).is_some_and(|held| held.is_none())
}

/// How long [`screen_free`] waits for the screen's lock.
const SCREEN_FREE_WAIT: Duration = Duration::from_millis(50);

/// The background for a take: the one the terminal said already in this
/// process (`learnt`: a plain run's query, an earlier take's, the TUI's
/// through the bridge), else asked now ([`query_background`]), with what
/// was typed meanwhile.
fn screen_background(
    tty: &mut File,
    learnt: Option<aspect_theme::Appearance>,
) -> (Option<bool>, Vec<u8>) {
    match learnt {
        Some(bg) => (Some(bg == aspect_theme::Appearance::Dark), vec![]),
        None => query_background(tty, BACKGROUND_WAIT),
    }
}

/// A screen method's terminal write or mode change, done; one a terminal
/// gone refused ([`hung_up`]) as well.
fn gone_is_fine(done: std::io::Result<()>) -> anyhow::Result<NoneType> {
    match done {
        Err(e) if !hung_up(&e) => Err(e.into()),
        _ => Ok(NoneType),
    }
}

/// `HELD` locked for a take, with `tty`'s modes as they are then, which the
/// screen restores on leaving. Fails while a screen is held, or when
/// `in_foreground` says this process is not the terminal's foreground job
/// (another job has the terminal). A release in progress is waited out
/// ([`RELEASING`]): the modes read are the terminal's own, not a screen's,
/// and the take captures fds 1 and 2 only once the last screen's dump and
/// replays are written. The job is asked whether it is in the foreground
/// right before the modes are read, after any wait: Ctrl+Z and `bg`, or
/// `fg`, may come meanwhile.
fn claim(
    tty: &File,
    in_foreground: impl FnOnce() -> bool,
) -> anyhow::Result<(MutexGuard<'static, Option<Held>>, Termios)> {
    let held = wait_out_releases(lock_held());
    if held.is_some() {
        anyhow::bail!("the terminal is already taken");
    }
    // From a background job, changing the terminal's modes would stop this
    // process (SIGTTOU), and its modes are the foreground job's.
    if !in_foreground() {
        anyhow::bail!("the terminal belongs to another job: this one runs in the background");
    }
    let saved_termios = termios::tcgetattr(tty)?;
    Ok((held, saved_termios))
}

/// `held` (`HELD` locked) once no release is in progress ([`RELEASING`]):
/// its dump and replays written, fds 1 and 2 given back. The lock is let go
/// while it waits.
fn wait_out_releases(
    mut held: MutexGuard<'static, Option<Held>>,
) -> MutexGuard<'static, Option<Held>> {
    // The end is signalled under the lock where it can be, so a wake-up is
    // rarely missed; the timeout looks again in case.
    while RELEASING.load(Ordering::SeqCst) > 0 {
        held = RELEASES_ENDED
            .wait_timeout(held, LOCK_RETRY)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    held
}

/// Take the terminal; see the module docs. Its generation. Refused while
/// this process runs in the background (another job has the terminal).
/// With `interrupts` false, Ctrl+C, Ctrl+Z and Ctrl+\ are keys from the
/// first mode change on (`Screen.interrupts`), so none typed while the
/// terminal's answers are awaited signals this process.
fn take(alternate: bool, interrupts: bool) -> anyhow::Result<u64> {
    // Stdout is not flushed: a writer waiting on a stdout nobody reads may
    // hold its lock, and the take would wait on it. The CLI's own output
    // goes to the screen from here on ([`route`]), not through std's
    // buffer. A partial line std still buffers is flushed by the dump where
    // stdout is the terminal; to a stdout that isn't, it goes out with the
    // next write through std, after the release.
    axl_types::terminal::settle();
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|e| anyhow::anyhow!("no terminal to take: {e}"))?;
    let (mut held, now) = claim(&tty, || in_foreground(tty.as_raw_fd()))?;
    // The modes every release and the exit put back: the first take's,
    // though a later take finds the ones a program lent the terminal left.
    INTERRUPTS_OFF.store(false, Ordering::SeqCst);
    let saved_termios = FIRST_MODES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert(now)
        .clone();
    let mut cbreak = saved_termios.clone();
    // Keys as they are typed, unechoed; ISIG as `interrupts` says.
    // No flow control: Ctrl+S would stop the screen's writes.
    cbreak.input_flags.remove(InputFlags::IXON);
    // No IEXTEN: Ctrl+O would discard the screen's output, Ctrl+V eat keys.
    cbreak
        .local_flags
        .remove(LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::IEXTEN);
    cbreak.control_chars[SpecialCharacterIndices::VMIN as usize] = 0;
    cbreak.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
    cbreak.local_flags.set(LocalFlags::ISIG, interrupts);
    ignore_quit();
    termios::tcsetattr(&tty, SetArg::TCSANOW, &cbreak)?;
    let undo_termios = |e: std::io::Error| {
        let _ = termios::tcsetattr(&tty, SetArg::TCSANOW, &saved_termios);
        e
    };

    {
        use std::io::IsTerminal;
        mark_captured(Some((
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        )));
    }
    let capture = Arc::new(Feed::default());
    let forget_tty = || {
        mark_captured(None);
        crate::out::set_capture_copies(false);
        ROUTER.set(None);
    };
    // No write half to the terminal and half to the capture.
    let moving = axl_types::terminal::every_turn_within(SWITCH_WAIT);
    let stdout = Redirect::new(1, capture.clone(), Source::Stdout, true)
        .inspect_err(|_| forget_tty())
        .map_err(undo_termios)?;
    let stderr = match Redirect::new(2, capture.clone(), Source::Stderr, true) {
        Ok(r) => r,
        Err(e) => {
            stdout.restore();
            forget_tty();
            return Err(undo_termios(e).into());
        }
    };
    // Once both are captured, the capture copies them, and the CLI's own
    // output goes to the screen instead ([`route`]). The screen is dumped on
    // leaving, from here on.
    crate::out::set_capture_copies(true);
    ROUTER.set(Some((&capture, &stdout, &stderr)));
    set_dump_mark();
    drop(moving);

    let mut tty = tty;
    let enter = entering(alternate, RELEASED.load(Ordering::SeqCst));
    if let Err(e) = tty.write_all(&enter).and_then(|()| tty.flush()) {
        stderr.restore();
        stdout.restore();
        forget_tty();
        let _ = termios::tcsetattr(&tty, SetArg::TCSANOW, &saved_termios);
        return Err(e.into());
    }
    // Asked once the modes are set, so the answer is read, not echoed; not
    // again where the terminal said it already.
    let (dark, typed) = screen_background(&mut tty, crate::theme::learnt_background());
    if let Some(dark) = dark {
        crate::theme::learn_background(if dark {
            aspect_theme::Appearance::Dark
        } else {
            aspect_theme::Appearance::Light
        });
    }
    install_panic_hook();
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::SeqCst);
    remember_for_crash(
        generation,
        tty.as_raw_fd(),
        &saved_termios,
        stdout.saved.as_raw_fd(),
        stderr.saved.as_raw_fd(),
        alternate,
    );
    axl_types::stream::set_terminal_input(suspend, resume);
    stop_with_the_screen();
    *held = Some(Held {
        generation,
        tty,
        saved_termios,
        cbreak,
        stdout: Some(stdout),
        stderr: Some(stderr),
        last_frame: LastFrame::Text(vec![]),
        frame_size: None,
        shows_last_rows: false,
        last_full_draw: Instant::now(),
        mouse_on: false,
        alternate,
        suspended: false,
        suspends: 0,
        capture,
        keys: Keys {
            pending: typed,
            ..Keys::default()
        },
    });
    Ok(generation)
}

/// How long a forced release waits for the output order's locks and the
/// screen's, and a suspend for the output order's: one replaying to a
/// stalled stdout holds them, and the exit, or Ctrl+Z, must not wait it out.
/// Every release and suspend also waits this long at most for the crash
/// state's writers' lock, to withdraw its state ([`forget_for_crash`]).
const LOCK_WAIT: Duration = Duration::from_millis(500);

/// Put back a screen still held: the terminal's modes, the main screen, the
/// process's stdout and stderr, and then what was captured from each,
/// written to it; first, what was held while a program has the terminal
/// lent (`run_with_terminal()`, a forced exit's lines after it). Then the
/// terminal's interrupts back on where they were left off for a take that
/// never came ([`interrupts_left_off`]: a screen that read Ctrl+C as a key,
/// or a program lent the terminal after it). Whether one was held.
///
/// Returns in bounded time unless it gets the screen's lock and the
/// terminal itself then stops taking output (the leave sequence's write
/// waits on it; the drain after it is bounded and the modes are set at
/// once): the locks are waited on for `LOCK_WAIT`, and the crash state's
/// writers' lock for another at most (about 1 s in all), and the replay,
/// run without them, gives up on a destination that takes nothing for
/// `STALL_LIMIT`. A frame, or another release giving the terminal back,
/// still holding the screen's lock after that (stuck in a write to a
/// terminal that takes nothing) gets the crash path's restore instead,
/// with nothing replayed, which waits a moment at most for the terminal to
/// be ready for each write ([`restore_terminal_after_crash`]). Only this
/// call is bounded: that release still holds stdout's and stderr's turns,
/// so a later write to them waits for it.
pub fn release_all() -> bool {
    // Output held while a program has the terminal, given back first: a
    // forced exit's lines then reach the terminal. A give-back the lending
    // thread has under way (its lend just ended) is waited for, up to
    // `LOCK_WAIT`, so these lines are not written into the capture as it
    // ends.
    if let Some(mut lent) = lock_until(&LENT, Instant::now() + LOCK_WAIT) {
        drop(lent.take());
    }
    let deadline = Instant::now() + LOCK_WAIT;
    // No forwarder writes into the replay (see [`OUTPUT_ORDER`]), unless one
    // holds a lock past the deadline.
    let mut order = Order::lock_until(deadline);
    let Some(held) = lock_until(&HELD, deadline) else {
        restore_terminal_after_crash();
        return true;
    };
    let was = release_dumping(held, &mut order);
    // A screen that read Ctrl+C as a key gave the terminal back with its
    // interrupts off; at the end, nothing takes it again to want them so.
    interrupts_back_on();
    was
}

/// Give a held screen back for a while, for something that needs
/// the real terminal (a prompt reading stdin, an interactive child): the
/// task's output so far dumped to it ([`dump_output_turned`]) and stdout's captured
/// lines to a stdout that is not the terminal, the main screen (the screen's
/// own cleared first), its modes and stdout and stderr back, the capture's
/// copies stopped, and no answer to its own queries or key typed for it left
/// for the child to read ([`drop_answers_due`]). Whether
/// one was given back, for [`resume`], which each true needs once: a screen
/// already suspended counts another, and comes back with the last resume.
/// None held: false.
pub(crate) fn suspend() -> bool {
    interrupts_back_on();
    let finishing;
    let moving;
    {
        // Bounded, as a release's: one replaying to a stalled stdout holds
        // these, and Ctrl+Z must not wait it out.
        let _order = Order::lock_until(Instant::now() + LOCK_WAIT);
        let mut held = lock_held();
        let Some(h) = held.as_mut() else {
            return false;
        };
        if h.suspended {
            h.suspends += 1;
            return true;
        }
        h.suspends = 1;
        moving = give_back_descriptors([h.stdout.as_mut(), h.stderr.as_mut()]);
        // The child gets a quiet terminal: no answer meant for the screen
        // in its input, no frame left on the screen it leaves.
        drop_answers_due(&mut h.tty);
        if h.alternate {
            let _ = h.tty.write_all(CLEAR);
        }
        let _ = h.tty.write_all(leave(h.alternate));
        let _ = h.tty.write_all(wheel_restore());
        let _ = h.tty.flush();
        let _ = termios::tcsetattr(&h.tty, SetArg::TCSANOW, &h.saved_termios);
        forget_for_crash(h.generation);
        mark_captured(None);
        // What the capture read before now stays in its feed, for the screen.
        finishing = (h.stdout.take(), h.stderr.take());
        h.suspended = true;
    }
    let held = moving.holds(2);
    dump_output_turned(DUMP_LINES, &older_lines_note(), held);
    drop(moving);
    // After the dump: what a child still writes into a capture comes after
    // it. Stdout's lines go to a stdout that is not the terminal, as on a
    // release: the dump showed them on the terminal only.
    let (stdout, stderr) = finishing;
    if let Some(r) = stdout {
        // SAFETY: isatty on a descriptor the redirect owns.
        let tty = unsafe { libc::isatty(r.saved.as_raw_fd()) } == 1;
        r.finish(!tty);
    }
    if let Some(r) = stderr {
        r.finish(false);
    }
    true
}

/// Ctrl+Z (SIGTSTP) while a screen holds the terminal: the screen is given
/// back first ([`suspend`]: the main screen, the shell's modes), then the
/// process stops (SIGSTOP); once continued (`fg`) the screen is taken again,
/// redrawn ([`resume`]). With no screen held it just stops, as by default.
/// Installed once, with the first screen; the signal handler only
/// writes a byte to a pipe a thread reads.
fn stop_with_the_screen() {
    static ONCE: Once = Once::new();
    static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    extern "C" fn on_tstp(_: libc::c_int) {
        let fd = WAKE.load(Ordering::SeqCst);
        if fd >= 0 {
            // SAFETY: write(2) is async-signal-safe; a full pipe drops it.
            unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        }
    }
    ONCE.call_once(|| {
        let Ok((read, write)) = std::io::pipe() else {
            return;
        };
        WAKE.store(
            std::os::fd::IntoRawFd::into_raw_fd(OwnedFd::from(write)),
            Ordering::SeqCst,
        );
        let spawned = std::thread::Builder::new()
            .name("term-tstp".into())
            .spawn(move || {
                let mut read = read;
                let mut byte = [0u8; 1];
                while std::io::Read::read(&mut read, &mut byte).is_ok_and(|n| n == 1) {
                    let suspended = suspend();
                    // SAFETY: stopping this process, as Ctrl+Z asked.
                    unsafe { libc::raise(libc::SIGSTOP) };
                    if suspended {
                        resume();
                    }
                }
            });
        if spawned.is_ok() {
            // SAFETY: a handler that only calls write(2).
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_tstp as *const () as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(libc::SIGTSTP, &action, std::ptr::null_mut());
            }
        }
    });
}

/// Whether a screen holds the terminal now, not given back: a child spawned
/// meanwhile has no terminal of its own.
pub(crate) fn screen_holds_terminal() -> bool {
    lock_held().as_ref().is_some_and(|h| !h.suspended)
}

/// Whether a screen is held now, given back for a while ([`suspend`]) or
/// not.
pub(crate) fn screen_taken() -> bool {
    lock_held().is_some()
}

/// Take a screen [`suspend`] gave back again: its modes, the alternate
/// screen, the mouse when it had it, stdout and stderr captured again, its
/// last frame drawn whole when the terminal is the size it was drawn for
/// (else left clear for the next frame, which reads the size anew;
/// [`enter_and_redraw`]), and a dump on leaving from here on. A no-op unless
/// one is suspended.
pub(crate) fn resume() {
    let mut held = lock_held();
    let Some(h) = held.as_mut().filter(|h| h.suspended) else {
        return;
    };
    h.suspends = h.suspends.saturating_sub(1);
    if h.suspends > 0 {
        return;
    }
    let moving = axl_types::terminal::every_turn_within(SWITCH_WAIT);
    let redirected = (
        Redirect::new(1, h.capture.clone(), Source::Stdout, true),
        Redirect::new(2, h.capture.clone(), Source::Stderr, true),
    );
    if let (Ok(out), Ok(err)) = &redirected {
        // Once both are captured, as at the take: the next dump starts here.
        crate::out::set_capture_copies(true);
        ROUTER.set(Some((&h.capture, out, err)));
        set_dump_mark();
    }
    drop(moving);
    match redirected {
        (Ok(out), Ok(err)) => {
            h.stdout = Some(out);
            h.stderr = Some(err);
        }
        (out, err) => {
            // Without its captures the screen would be drawn over: it stays
            // given back, the task's lines going to the terminal.
            for r in [out.ok(), err.ok()].into_iter().flatten() {
                r.restore();
            }
            return;
        }
    }
    // What the prompt or child left unread (a newline after its answer) is
    // not the screen's first key.
    let _ = termios::tcflush(&h.tty, termios::FlushArg::TCIFLUSH);
    let _ = termios::tcsetattr(&h.tty, SetArg::TCSANOW, &h.cbreak);
    let mut enter = entering(h.alternate, true);
    if h.mouse_on {
        enter.extend_from_slice(MOUSE_ON);
    }
    enter_and_redraw(h, enter);
    {
        use std::io::IsTerminal;
        mark_captured(Some((
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
        )));
    }
    if let (Some(out), Some(err)) = (&h.stdout, &h.stderr) {
        remember_for_crash(
            h.generation,
            h.tty.as_raw_fd(),
            &h.saved_termios,
            out.saved.as_raw_fd(),
            err.saved.as_raw_fd(),
            h.alternate,
        );
    }
    h.suspended = false;
}

/// `enter`, a resume's modes, written to the screen's terminal with its
/// last frame after them, drawn whole, when the terminal is the size it
/// was drawn at; else the screen stays clear until its next frame, which
/// reads the size anew. Inline, nothing is drawn: the next frame draws
/// below what the child left. Rows drawn so are the ones shown
/// ([`Held::shows_last_rows`]), so the next draw writes only what changed
/// since.
fn enter_and_redraw(h: &mut Held, mut enter: Vec<u8>) {
    let mut drew_rows = false;
    if let Some((_, height)) = h
        .frame_size
        .filter(|&size| h.alternate && Some(size) == size_of(h.tty.as_raw_fd()))
    {
        enter.extend_from_slice(&synchronized(&h.last_frame.full_bytes(height as usize)));
        drew_rows = matches!(h.last_frame, LastFrame::Rows(_));
    }
    let wrote = h.tty.write_all(&enter).and_then(|()| h.tty.flush()).is_ok();
    h.shows_last_rows = drew_rows && wrote;
    if h.shows_last_rows {
        h.last_full_draw = Instant::now();
    }
}

/// [`release_all`] for the screen in `held`: the task's output since the
/// screen was taken written from `output.ansi` ([`dump_output_turned`]) when
/// there is one to write, else what was captured replayed. Whether one was
/// held.
fn release_dumping(held: MutexGuard<'_, Option<Held>>, order: &mut Order) -> bool {
    let was = held.is_some();
    let dumping = was && dump_ready();
    let older = older_lines_note();
    let _ = release(
        held,
        !dumping,
        dumping.then_some((DUMP_LINES, older.as_str())),
        order,
    );
    was
}

/// [`release_all`] for the screen in `slot`, stderr's capture written to it
/// only with `replay_stderr`. Without it, stdout's is written only where
/// stdout is not the terminal (a screen that shows what it captured has
/// shown that too), and what the captures still held, read as they stopped, is
/// returned as lines for the screen to write itself. Stderr's capture goes
/// first, and its lock in `order` is let go before stdout's replay when the
/// two are different files: a stdout nobody reads holds up stdout alone.
///
/// With `dump` (its newest lines, and the line saying how many older ones
/// it left out), the task's output since the screen was taken is dumped
/// ([`dump_output_turned`]) right after the main screen comes back, before any
/// replay, with `order` and every target giving the descriptors back took
/// still held: no line written meanwhile shows both live and in the dump,
/// nor before it. A target given up on there (a writer stalled on it) is
/// not held; the dump takes stderr's turn itself if it is that one.
///
/// The terminal is given back whole (the main screen, its modes, fds 1 and
/// 2, the crash state withdrawn) with `slot` still locked, so no take reads
/// a screen's modes as the terminal's, nor does anything else see the screen
/// gone before that. The dump and the replays, which wait on a slow
/// destination, run with it let go, and a take waits for them ([`claim`]).
fn release(
    mut slot: MutexGuard<'_, Option<Held>>,
    replay_stderr: bool,
    dump: Option<(usize, &str)>,
    order: &mut Order,
) -> Vec<String> {
    let Some(mut held) = slot.take() else {
        return vec![];
    };
    // SAFETY: isatty on a descriptor the redirect owns.
    let stdout_tty = held
        .stdout
        .as_ref()
        .is_none_or(|r| unsafe { libc::isatty(r.saved.as_raw_fd()) } == 1);
    // Both descriptors back first, so a crash during the replays below
    // reports to the terminal.
    let moving = give_back_descriptors([held.stdout.as_mut(), held.stderr.as_mut()]);
    let _ = held.tty.write_all(leave(held.alternate));
    let _ = held.tty.write_all(wheel_restore());
    let _ = held.tty.flush();
    RELEASED.store(true, Ordering::SeqCst);
    let keys = !held.cbreak.local_flags.contains(LocalFlags::ISIG);
    RELEASED_KEYS.store(keys, Ordering::SeqCst);
    WHEEL.store(WHEEL_UNTOUCHED, Ordering::SeqCst);
    // The mouse off reaches the terminal before unread input is dropped, so
    // no report it sent before then is left for the shell; bounded, since a
    // terminal that hung up (its window closed) never drains, where a
    // `TCSAFLUSH` would wait on it for ever. Keys typed but never read go
    // too, before the modes are set: the shell would run them.
    drain_output(held.tty.as_raw_fd(), RELEASE_DRAIN);
    // A screen that read Ctrl+C as a key gives the terminal back with its
    // interrupts still off (`interrupts_left_off`): one typed before a
    // program lent it next is its foreground group is a key for the next
    // take, not a signal to this process. The program turns them on as it
    // takes the terminal; the process's end, where none does.
    let mut modes = held.saved_termios.clone();
    if keys {
        modes.local_flags.remove(LocalFlags::ISIG);
        interrupts_left_off();
    }
    let _ = termios::tcflush(&held.tty, termios::FlushArg::TCIFLUSH);
    let _ = termios::tcsetattr(&held.tty, SetArg::TCSANOW, &modes);
    forget_for_crash(held.generation);
    mark_captured(None);
    let _releasing = Releasing::begin();
    drop(slot);
    // Let go before `_releasing` however this ends, unwinding too: its drop
    // takes `HELD`, which comes before the targets.
    let moving = moving;
    let all_held = moving.holds(2);
    if let Some((max_lines, older)) = dump {
        dump_output_turned(max_lines, older, all_held);
    }
    drop(moving);
    let one_file = match (&held.stdout, &held.stderr) {
        (Some(o), Some(e)) => same_file(o.saved.as_raw_fd(), e.saved.as_raw_fd()),
        _ => false,
    };
    let stdout = held.stdout.take();
    if one_file && let Some(r) = stdout {
        r.finish(replay_stderr || !stdout_tty);
        if let Some(r) = held.stderr.take() {
            r.finish(replay_stderr);
        }
    } else {
        if let Some(r) = held.stderr.take() {
            r.finish(replay_stderr);
        }
        order.err = None;
        if let Some(r) = stdout {
            r.finish(replay_stderr || !stdout_tty);
        }
    }
    if replay_stderr {
        return vec![];
    }
    held.capture.drain().colours
}

/// The longest `release` waits for the terminal to send what it wrote
/// ([`drain_output`]) before it drops unread input and sets the modes.
const RELEASE_DRAIN: Duration = Duration::from_millis(100);

/// Wait for the terminal `fd` to send what it was written, as a release
/// does before it sets the modes: at most [`RELEASE_DRAIN`], so a terminal
/// that hung up never holds the caller.
pub(crate) fn drain_terminal(fd: std::os::fd::RawFd) {
    drain_output(fd, RELEASE_DRAIN);
}

/// Set once a screen has been released in this process: the terminal has
/// been the user's or a program's since (`Command.run_with_terminal()`),
/// so the next take resets the key modes one may have left ([`KEYS_RESET`]).
static RELEASED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the screen released last read Ctrl+C as a key
/// (`interrupts(False)`): a program lent the terminal after it gives it
/// back with interrupts off ([`released_reads_interrupts_as_keys`]).
static RELEASED_KEYS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the screen released last read Ctrl+C, Ctrl+Z and Ctrl+\ as
/// keys, so the terminal comes back from a program lent it with its
/// interrupts off, for the next take to read one typed meanwhile as a key.
pub(crate) fn released_reads_interrupts_as_keys() -> bool {
    RELEASED_KEYS.load(Ordering::SeqCst)
}

/// Set while the terminal's interrupts are off after a screen that read
/// Ctrl+C as a key was released, or a program lent the terminal after it
/// ended, for the next take to read a Ctrl+C typed meanwhile as a key
/// ([`interrupts_left_off`]); a take clears it, a program lent the
/// terminal turns them on as it takes it (`run_with_terminal()`), and the
/// process's end without either puts them back on ([`release_all`]).
pub(super) static INTERRUPTS_OFF: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Note that the terminal's interrupts were left off, as a screen that read
/// Ctrl+C as a key was released, or a program lent the terminal after it
/// ended ([`released_reads_interrupts_as_keys`]).
pub(crate) fn interrupts_left_off() {
    INTERRUPTS_OFF.store(true, Ordering::SeqCst);
}

/// The terminal's interrupts on again where they were left off for a take
/// that never came ([`interrupts_left_off`]), from the foreground only: at
/// the process's end, and before the terminal is given back to the shell
/// for a while ([`suspend`]). A program lent the terminal turns them on
/// itself once it is the foreground group (`run_with_terminal()`).
pub(crate) fn interrupts_back_on() {
    if !INTERRUPTS_OFF.load(Ordering::SeqCst) {
        return;
    }
    let Ok(tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return;
    };
    if !in_foreground(tty.as_raw_fd()) {
        return;
    }
    // In the foreground, where the modes can be set: noted done only now.
    INTERRUPTS_OFF.store(false, Ordering::SeqCst);
    if let Ok(mut modes) = termios::tcgetattr(&tty) {
        modes.local_flags.insert(LocalFlags::ISIG);
        let _ = termios::tcsetattr(&tty, SetArg::TCSANOW, &modes);
    }
}

/// The terminal's modes as the process's first take found them: what
/// every release and the exit put back, though a later take finds the
/// modes a program lent the terminal left (interrupts off, as
/// [`released_reads_interrupts_as_keys`] gives it back).
static FIRST_MODES: Mutex<Option<Termios>> = Mutex::new(None);

/// The key modes a program killed before it could restore them leaves set,
/// put back: the kitty keyboard protocol's mode it pushed popped (`CSI <
/// u`), the cursor keys sent as `CSI` again (DECCKM off, `?1l`) and the
/// keypad numeric (`ESC >`). Written ahead of [`ENTER`] on a take after a
/// release and on a resume, so the screen reads keys as the shell's.
const KEYS_RESET: &[u8] = b"\x1b[<u\x1b[?1l\x1b>";

/// What takes the terminal for a screen: [`ENTER`], or [`ENTER_INLINE`] for
/// one drawn inline, after [`KEYS_RESET`] when the terminal has been given
/// up since (`given_up`).
fn entering(alternate: bool, given_up: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if given_up {
        out.extend_from_slice(KEYS_RESET);
    }
    out.extend_from_slice(if alternate { ENTER } else { ENTER_INLINE });
    out
}

/// Ctrl+\ (SIGQUIT) does nothing from the first take on: a screen that
/// keeps interrupts on, and the moments around a terminal lent (from a
/// release to the program's own process group taking the terminal, and
/// from its end to the next take), have the terminal's ISIG on with this
/// process in the foreground, where SIGQUIT's default would end it with a
/// core dump, the terminal left as the screen had it. Caught by a handler
/// that does nothing, never ignored, so a program this process starts
/// gets SIGQUIT at its default.
fn ignore_quit() {
    static ONCE: Once = Once::new();
    extern "C" fn on_quit(_: libc::c_int) {}
    ONCE.call_once(|| {
        // SAFETY: a handler that does nothing.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_quit as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGQUIT, &action, std::ptr::null_mut());
        }
    });
}

/// Whichever of fds 1 and 2 is the terminal, captured while a program
/// has the terminal (`Command.run_with_terminal()`), put back when
/// dropped, what was written to it then written to the terminal.
struct LentOutput {
    stdout: Option<Redirect>,
    stderr: Option<Redirect>,
}

/// The CLI's writes to fds 1 and 2 held ([`axl_types::terminal::every_turn_within`]),
/// for a program about to be lent the terminal: [`quiet_while_lent`] lets
/// them go once it captured them. A screen's release in progress is waited
/// out first ([`wait_out_releases`]), as a take waits it out, so the lend
/// captures fds 1 and 2 only once they are given back and that screen's
/// output written. Each target is waited for at most [`SWITCH_WAIT`] (100
/// ms): one a writer holds past that (stalled on a full terminal) is not
/// held, and what that writer writes next can still reach the terminal
/// ahead of the program's output.
pub(crate) fn hold_writes() -> axl_types::terminal::Turns {
    drop(wait_out_releases(lock_held()));
    axl_types::terminal::every_turn_within(SWITCH_WAIT)
}

/// Keep this process off the terminal while a program it started has it:
/// whichever of fds 1 and 2 is the terminal captured as a screen captures
/// it, with the CLI's own output routed past it, copied to the task's
/// output files as it comes. A stray write to the terminal from the
/// background would land on the program's display, or, with `stty
/// tostop`, stop this process. One that is not the terminal (a file, a
/// pipe) is left as it is. Dropped once this process has the terminal
/// back, what was written is written to the terminal then (as
/// [`Redirect::restore`] does), so a task that keeps no output files
/// loses none of it either. None when neither is the terminal, or they
/// could not be captured (the writes then go where they would).
///
/// `held` are the CLI's writes held since before the program was spawned
/// ([`hold_writes`]), let go once the capture is in place: what the CLI
/// writes as the program starts (a child's output passed on) waits for the
/// capture rather than landing on the terminal ahead of the program's.
pub(crate) fn quiet_while_lent(held: axl_types::terminal::Turns) -> Option<LentQuiet> {
    use std::io::IsTerminal;
    let (out_tty, err_tty) = (
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
    );
    if !out_tty && !err_tty {
        return None;
    }
    install_panic_hook();
    let capture = Arc::new(Feed::default());
    let moving = held;
    // Set aside for a crash before either is captured, so none finds them
    // captured with nothing to put back.
    crash::remember_lent([out_tty.then_some(1), err_tty.then_some(2)]);
    let stdout = if out_tty {
        match Redirect::new(1, capture.clone(), Source::Stdout, true) {
            Ok(r) => Some(r),
            Err(_) => {
                crash::forget_lent();
                return None;
            }
        }
    } else {
        None
    };
    let stderr = if err_tty {
        match Redirect::new(2, capture.clone(), Source::Stderr, true) {
            Ok(r) => Some(r),
            Err(_) => {
                if let Some(r) = stdout {
                    r.restore();
                }
                crash::forget_lent();
                return None;
            }
        }
    } else {
        None
    };
    crate::out::set_capture_copies(true);
    ROUTER.set_some(Some((&capture, stdout.as_ref(), stderr.as_ref())));
    *LENT.lock().unwrap_or_else(|p| p.into_inner()) = Some(LentOutput { stdout, stderr });
    drop(moving);
    Some(LentQuiet)
}

/// The output held while a program has the terminal ([`quiet_while_lent`]),
/// kept here rather than on the lending thread's stack, so a forced exit,
/// which runs no destructor of that thread, still gives it back
/// ([`release_all`], [`give_back_lent_output`]). Locked for the whole of a
/// give-back.
static LENT: Mutex<Option<LentOutput>> = Mutex::new(None);

/// What [`quiet_while_lent`] gives: the held output given back, fds 1 and 2
/// with it, when dropped (as the lend ends), unless a forced exit did first.
pub(crate) struct LentQuiet;

impl Drop for LentQuiet {
    fn drop(&mut self) {
        give_back_lent_output();
    }
}

/// Fds 1 and 2 back on the terminal and what was written meanwhile written
/// there, where a program still has the terminal lent ([`LENT`]), as its
/// lend ends. The lock is held until both are done, so a forced exit
/// ([`release_all`]) that comes meanwhile waits for them rather than
/// writing its lines into the capture.
fn give_back_lent_output() {
    let mut lent = LENT.lock().unwrap_or_else(|p| p.into_inner());
    drop(lent.take());
}

impl Drop for LentOutput {
    fn drop(&mut self) {
        drop(give_back_descriptors([
            self.stdout.as_mut(),
            self.stderr.as_mut(),
        ]));
        // Forgotten once fds 1 and 2 are back: a crash before then puts
        // them back itself.
        crash::forget_lent();
        for r in [self.stdout.take(), self.stderr.take()]
            .into_iter()
            .flatten()
        {
            r.finish(true);
        }
    }
}

/// What takes the terminal for the screen: the alternate screen
/// (`?1049h`), no wrapping (`?7l`), the cursor hidden (`?25l`), bracketed
/// paste (`?2004h`), cleared, the cursor at the top left.
const ENTER: &[u8] = b"\x1b[?1049h\x1b[?7l\x1b[?25l\x1b[?2004h\x1b[2J\x1b[H";

/// What gives the terminal back its cursor, the mouse (`mouse(True)`), a
/// synchronized update a frame cut short left open (`?2026`), bracketed
/// paste, wrapping, the mouse pointer's shape a frame set (OSC 22, which a
/// terminal that has none ignores) and the main screen; its wheel
/// (`wheel_keys`) is put back as it was apart ([`wheel_restore`]).
const LEAVE: &[u8] = b"\x1b[?2026l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?7h\x1b[?25h\x1b]22;default\x1b\\\x1b[?1049l";

/// What takes the terminal for a screen drawn inline on the main screen
/// (`take(alternate = False)`): as [`ENTER`], without the alternate screen
/// or the clear, so what the terminal shows stays above it.
const ENTER_INLINE: &[u8] = b"\x1b[?7l\x1b[?25l\x1b[?2004h";

/// What gives back a screen drawn inline: as [`LEAVE`], without leaving an
/// alternate screen it never entered.
const LEAVE_INLINE: &[u8] = b"\x1b[?2026l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?7h\x1b[?25h\x1b]22;default\x1b\\";

/// [`LEAVE`] or, for a screen drawn inline, [`LEAVE_INLINE`].
fn leave(alternate: bool) -> &'static [u8] {
    if alternate { LEAVE } else { LEAVE_INLINE }
}

/// Clear the screen and put the cursor at the top left.
const CLEAR: &[u8] = b"\x1b[2J\x1b[H";

/// Report the mouse: presses, drags with a button held and moves without
/// one (`?1000h`, `?1002h`, `?1003h`), in SGR's encoding (`?1006h`).
const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";

/// Leave the mouse to the terminal again: [`MOUSE_ON`] undone.
const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

/// Begin a synchronized update (DEC mode 2026): the terminal holds what it
/// draws until [`SYNC_END`].
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";

/// End a synchronized update: the terminal shows what it held.
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// `frame` as one synchronized update ([`SYNC_BEGIN`]): the terminal holds
/// what it draws until the end, so a frame never shows half drawn.
fn synchronized(frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.len() + SYNC_BEGIN.len() + SYNC_END.len());
    out.extend_from_slice(SYNC_BEGIN);
    out.extend_from_slice(frame);
    out.extend_from_slice(SYNC_END);
    out
}

/// What a feed drained, a line each as `[line, links, coloured, seq, ms]`,
/// `ms` when it ended, in ms since `started` (when the bridge was
/// accepted): what a bridged child's `ctx.std.bridge.cli_lines()` hands
/// out.
pub(crate) fn lines_linked_and_coloured(
    got: Drained,
    started: std::time::Instant,
) -> serde_json::Value {
    serde_json::json!(
        got.lines
            .into_iter()
            .zip(got.links)
            .zip(got.colours)
            .zip(got.seqs)
            .zip(got.ended_at)
            .map(|((((line, links), coloured), seq), at)| {
                let ms = crate::engine::bridge::ms_since(at, started);
                serde_json::json!([line, links, coloured, seq, ms])
            })
            .collect::<Vec<_>>()
    )
}

/// `Screen.release()` for the screen of `generation`: a no-op, returning
/// none, unless it holds the terminal.
fn release_screen(generation: u64, replay_stderr: bool) -> Vec<String> {
    // No forwarder writes while the screen goes and its capture is
    // replayed: its lines would land inside the replay's.
    let mut order = Order::lock();
    let held = lock_held();
    if held.as_ref().is_some_and(|h| h.generation == generation) {
        return release(held, replay_stderr, None, &mut order);
    }
    vec![]
}

/// `Screen.draw()` on the screen held: `rows` written, only those that
/// changed unless `full`, the screen's size changed, the terminal is not
/// known to show the last ones ([`Held::shows_last_rows`]) or every row was
/// last written [`FULL_REDRAW_AFTER`] ago; and kept as its last frame.
/// Nothing is written when nothing changed and there is no `prefix`, nor
/// while the screen is given back (a resume draws the rows whole).
fn draw_rows(h: &mut Held, mut rows: Vec<String>, prefix: &str, full: bool) -> std::io::Result<()> {
    let size = size_of(h.tty.as_raw_fd());
    let height = size.unwrap_or(FALLBACK_SIZE).1 as usize;
    let shown = match &h.last_frame {
        LastFrame::Rows(last)
            if h.shows_last_rows
                && !full
                && h.frame_size == size
                && h.last_full_draw.elapsed() < FULL_REDRAW_AFTER =>
        {
            Some(last.as_slice())
        }
        _ => None,
    };
    let every_row = shown.is_none();
    let mut out = prefix.as_bytes().to_vec();
    out.extend_from_slice(&rows_bytes(shown, &rows, height));
    rows.truncate(height);
    h.last_frame = LastFrame::Rows(rows);
    h.frame_size = size;
    h.shows_last_rows = false;
    if h.suspended {
        return Ok(());
    }
    if !out.is_empty() {
        h.tty
            .write_all(&synchronized(&out))
            .and_then(|()| h.tty.flush())?;
    }
    if every_row {
        h.last_full_draw = Instant::now();
    }
    h.shows_last_rows = true;
    Ok(())
}

/// Run `f` on the screen `this` took, when it still holds the terminal.
fn with_held<T>(
    this: values::Value,
    f: impl FnOnce(&mut Held) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let generation = generation_of(this)?;
    let mut held = lock_held();
    match held.as_mut() {
        Some(h) if h.generation == generation => f(h),
        _ => anyhow::bail!("the screen was released"),
    }
}

fn generation_of(this: values::Value) -> anyhow::Result<u64> {
    Ok(this
        .downcast_ref_err::<Screen>()
        .into_anyhow_result()?
        .generation)
}

/// The `std.term` namespace's values beside its types, which AXL reads
/// anywhere, a module's top level among them; the terminal itself is
/// `ctx.std.term` ([`Term`]).
#[starlark_module]
pub(crate) fn register_globals(globals: &mut GlobalsBuilder) {
    /// The most lines a screen's dump writes when the runtime writes it (a
    /// suspend, a release at exit): a screen that keeps its own log keeps
    /// as many, so the dump and the screen show the same lines.
    const dump_lines: i32 = DUMP_LINES as i32;

    /// How many cells a terminal draws `text` in: a wide character (`✅`,
    /// CJK) two, a combining mark or a zero-width character none, a
    /// one-cell character with U+FE0F after it (`⚠️`) two, and every code
    /// point below U+0300 one, a control character or a tab among them.
    fn width(#[starlark(require = pos)] text: &str) -> anyhow::Result<i32> {
        Ok(i32::try_from(text_width(text)).unwrap_or(i32::MAX))
    }

    /// `text` cut or padded with spaces to exactly `width` cells, as
    /// `width()` counts them, a tab written as two spaces; "" for a `width`
    /// of 0 or less: a row wider than the screen would wrap and scroll it.
    /// Cut, it keeps what fits in one cell less, then `…` (no `…` at a
    /// `width` of 1); a wide character that would cross the edge is left
    /// out with what follows it, padding in its place, and zero-width
    /// characters right after the last one kept stay. Only as much of a
    /// long `text` is measured as could show.
    fn fit(#[starlark(require = pos)] text: &str, width: i32) -> anyhow::Result<String> {
        Ok(fit_text(text, width.into()))
    }
}

/// `ctx.std.term`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.Term>")]
pub struct Term;

starlark_simple_value!(Term);

#[starlark_value(type = "std.Term")]
impl<'v> values::StarlarkValue<'v> for Term {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("term_methods", term_methods);
        Some(RES.methods())
    }
}

/// Whether the terminal UI could open on this process's terminal, the
/// terminal alone, as the CLI judged it ([`set_tui_can_open`]); unset, it
/// could not.
static TUI_CAN_OPEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Note whether the terminal UI could open on this process's terminal, the
/// terminal alone (no `--tui=false` counted), as the CLI judged it at its
/// start, for `std.term.tui_can_open`. The first note holds.
pub fn set_tui_can_open(can: bool) {
    let _ = TUI_CAN_OPEN.set(can);
}

#[starlark_module]
fn term_methods(registry: &mut MethodsBuilder) {
    /// The terminal's size as `(columns, rows)`, or None without one a
    /// screen could take: none at all, or this process in the background.
    fn size<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<NoneOr<(i32, i32)>> {
        Ok(NoneOr::from_option(terminal_size()))
    }

    /// How many URLs the CLI's own lines (`print()`, the banner, a
    /// screen's dump) have written out beside their links so far, as a
    /// terminal that shows no link (the macOS Terminal) has them; a build's
    /// console counts its own (`build.output_links_written`). A screen's
    /// dump counts once it is written, when the screen is released: a
    /// screen the task still holds at its end dumps after the task's own
    /// end hooks read this. 0 elsewhere.
    #[starlark(attribute)]
    fn links_written<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<u64> {
        Ok(crate::out::links_written())
    }

    /// The `console.write_link_urls` setting as it decides now: `"auto"`,
    /// where a link's URL is written beside it in a terminal that shows no
    /// link, or `"never"`. The task's Console resolves it from its arg, the
    /// environment and the `config.json` files; before that (a config.axl's
    /// own lines), only the environment and the files decide.
    #[starlark(attribute)]
    fn write_link_urls<'v>(
        #[allow(unused)] this: values::Value<'v>,
    ) -> anyhow::Result<&'static str> {
        Ok(match crate::out::write_link_urls() {
            crate::out::WriteLinkUrls::Auto => "auto",
            crate::out::WriteLinkUrls::Never => "never",
        })
    }

    /// Whether a screen is held now, by any feature.
    #[starlark(attribute)]
    fn taken<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<bool> {
        Ok(lock_held().is_some())
    }

    /// Whether the Aspect terminal UI could open on this terminal, the
    /// terminal alone, as the CLI judged it at its start
    /// ([`set_tui_can_open`]): one it can take, of a size it draws in, no
    /// coding agent running this, not `TERM=dumb`, no CI, not a run the TUI
    /// started. What tells a person where to look again (`aspect history
    /// open`, else `info`); `--tui=false` on this command changes nothing
    /// there (`std.history.open_refusal` counts it).
    #[starlark(attribute)]
    fn tui_can_open<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<bool> {
        Ok(TUI_CAN_OPEN.get().copied().unwrap_or(false))
    }

    /// Take the terminal for a screen of your own, drawn on the terminal's
    /// alternate screen, leaving the scrollback as it was; see `std.term`.
    /// With `alternate = False`, drawn inline on the main screen instead:
    /// what the terminal shows stays above it, and what the screen writes
    /// goes into its scrollback as any output does (the screen moves the
    /// cursor itself to redraw its own rows); `screen.alternate(True)`
    /// moves it to the alternate screen and back. Fails when there is no
    /// terminal, another screen holds it, or this process runs in the
    /// background (another job has the terminal). While another screen is
    /// being released, waits until its output is written.
    ///
    /// A process may take the terminal again once a screen is released
    /// (to give the terminal to a program, `Command.run_with_terminal()`):
    /// the new `Screen` sets the modes, captures stdout and stderr, reads
    /// keys and arms the crash restore anew, on the alternate screen or
    /// inline as `alternate` says, the mouse the terminal's until
    /// `mouse(True)`; the released `Screen` stays released. It first puts
    /// back the key modes a program may have left set (the kitty keyboard
    /// protocol, application cursor keys and keypad), as a program killed
    /// before it restored them would.
    ///
    /// With `interrupts = False`, as `screen.interrupts(False)` right after
    /// but from the first mode change on: Ctrl+C, Ctrl+Z and Ctrl+\ are
    /// keys, so none typed while the take waits on the terminal's answers
    /// (up to 150 ms) interrupts this process. For a screen taken back
    /// after a program had the terminal, which must never be interrupted:
    /// once a screen that read Ctrl+C as a key is released, the terminal
    /// comes back from the program with its interrupts off, so one typed
    /// as the program ends is a key to the next take. Every take after the
    /// first keeps the first one's modes as the ones to put back on
    /// release and on exit.
    ///
    /// From the first take on, Ctrl+\ (SIGQUIT) does nothing to this
    /// process: around a terminal lent, the terminal's interrupts can be on
    /// with this process in the foreground, where it would end it.
    fn take<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = true)] alternate: bool,
        #[starlark(require = named, default = true)] interrupts: bool,
    ) -> anyhow::Result<Screen> {
        Ok(Screen {
            generation: take(alternate, interrupts)?,
        })
    }
}

/// A screen taken with `ctx.std.term.take()`. Once released, its methods
/// fail, even after another screen is taken, but for `release()`, a no-op,
/// and `held`, False.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.term.Screen>")]
pub struct Screen {
    generation: u64,
}

starlark_simple_value!(Screen);

#[starlark_value(type = "std.term.Screen")]
impl<'v> values::StarlarkValue<'v> for Screen {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("screen_methods", screen_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn screen_methods(registry: &mut MethodsBuilder) {
    /// Write `text` to the terminal as it is, escape sequences and all, and
    /// flush. Draw a frame in one write: it is sent as one synchronized
    /// update (`?2026`, [`synchronized`]), which a terminal that knows it
    /// (iTerm2, kitty, WezTerm, Ghostty, Windows Terminal) shows whole, and
    /// any other ignores. On a terminal gone (closed, a hangup) it is
    /// dropped: the task's cancellation says so. For a frame drawn again
    /// and again, `draw()` writes only what changed.
    fn write<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] text: &str,
    ) -> anyhow::Result<NoneType> {
        with_held(this, |h| {
            h.last_frame = LastFrame::Text(text.as_bytes().to_vec());
            h.frame_size = size_of(h.tty.as_raw_fd());
            if h.suspended {
                return Ok(NoneType);
            }
            gone_is_fine(
                h.tty
                    .write_all(&synchronized(text.as_bytes()))
                    .and_then(|()| h.tty.flush()),
            )
        })
    }

    /// Draw a frame as its `rows`, one a line from the screen's top line,
    /// the lines below them blank: only the rows that changed since the
    /// last `draw()` are written, each placed on its line, its colours
    /// reset and its line cleared first, so a row must not count on a
    /// colour the row above leaves set; then the cursor goes to the bottom
    /// left, where it stays whichever rows were written (an input method's
    /// window follows it). Every row is written when `full`, on the first
    /// draw, after a resize, after `write()` or `alternate()`, once the
    /// screen given back for a while (a prompt, an interactive child) is
    /// taken again where its rows could not be drawn whole (another size, a
    /// `write()` frame, inline), and every few
    /// seconds while frames are drawn, which puts right what something
    /// else wrote to the terminal. Nothing is written when nothing changed
    /// and there is no `prefix`. Rows past the screen's last line are
    /// left out; the screen does not wrap, so a row wider than it is cut at
    /// its edge. `prefix` is written first, as it is (an OSC sequence: the
    /// pointer's shape, a copy), and is not kept for a resume to draw
    /// again. Sent as one synchronized update, as `write()` sends its text.
    fn draw<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] rows: UnpackList<String>,
        #[starlark(require = named, default = "")] prefix: &str,
        #[starlark(require = named, default = false)] full: bool,
    ) -> anyhow::Result<NoneType> {
        with_held(this, |h| {
            gone_is_fine(draw_rows(h, rows.items, prefix, full))
        })
    }

    /// Move the screen to the terminal's alternate screen (`on`), cleared,
    /// or back to the main screen as it was before (`?1049`), where a
    /// screen taken inline goes on drawing; a no-op when it is there
    /// already. The mouse goes with the alternate screen: `mouse(True)` is
    /// kept only there, the main screen's scrollback and selection the
    /// terminal's.
    fn alternate<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] on: bool,
    ) -> anyhow::Result<NoneType> {
        with_held(this, |h| {
            if h.alternate == on {
                return Ok(NoneType);
            }
            h.alternate = on;
            crash_alternate(h.generation, on);
            h.last_frame = LastFrame::Text(vec![]);
            if h.suspended {
                return Ok(NoneType);
            }
            let mut out: Vec<u8> = vec![];
            if on {
                out.extend_from_slice(b"\x1b[?1049h\x1b[2J\x1b[H");
                if h.mouse_on {
                    out.extend_from_slice(MOUSE_ON);
                }
            } else {
                out.extend_from_slice(MOUSE_OFF);
                out.extend_from_slice(b"\x1b[?1049l");
            }
            gone_is_fine(h.tty.write_all(&out).and_then(|()| h.tty.flush()))
        })
    }

    /// The terminal's size now as `(columns, rows)`; read it every frame to
    /// follow a resize.
    fn size<'v>(this: values::Value<'v>) -> anyhow::Result<(i32, i32)> {
        with_held(this, |h| {
            Ok(size_of(h.tty.as_raw_fd()).unwrap_or(FALLBACK_SIZE))
        })
    }

    /// The next key typed, by name, waiting up to `timeout_ms` (default 0,
    /// not at all); None when none was, or the terminal is gone (closed, a
    /// hangup, which the task's cancellation says). A printable character
    /// is itself; otherwise `up`, `down`, `left`, `right`, `shift-up`,
    /// `shift-down`, `shift-left`, `shift-right`, `alt-up`, `alt-down`,
    /// `alt-left`, `alt-right` (xterm's Alt, or Option as Meta),
    /// `ctrl-left`, `ctrl-right` (Ctrl with ↑ or ↓ is skipped), `pageup`,
    /// `pagedown`, `home`, `end`, `ctrl-home`, `ctrl-end`, `enter`, `tab`,
    /// `shift-tab`, `backspace`, `delete`, `esc`, `ctrl-<letter>`,
    /// `alt-<key>` (where the terminal sends Alt as Meta; an Esc and a key
    /// arriving in one read are the same bytes, so they read as Alt with
    /// that key, as every terminal program reads them: a person's Esc and
    /// next key are far enough apart to read as two, a script's or a
    /// paste's may not be),
    /// `alt-backspace`, `paste:<text>` (pasted text: bracketed paste is on
    /// while the screen is held; a long paste comes as several, the last
    /// maybe empty), `wheel-up` and `wheel-down` (the mouse's wheel, once
    /// `mouse(True)`), and its left button's `mouse-press:<col>:<row>`,
    /// `mouse-move:<col>:<row>` (the pointer moved, no button held),
    /// `mouse-drag:<col>:<row>` (moved while held) and
    /// `mouse-release:<col>:<row>`, from 0 at the top left (its other
    /// buttons are skipped), or `ctrl-@`, `ctrl-\`, `ctrl-]`, `ctrl-^`,
    /// `ctrl-_`. A key it does not know (a function key) is skipped. With `reading`, the wait is the
    /// screen held up for its reader (a finished screen, nothing left to
    /// do but read it): the task's recorded duration and its closing line
    /// leave it out ([`reader_wait`]). Any other wait, a screen polling keys
    /// while it works, is the task's time.
    fn key<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = 0)] timeout_ms: u32,
        #[starlark(require = named, default = false)] reading: bool,
    ) -> anyhow::Result<NoneOr<String>> {
        let _waited = ReaderWait((reading && timeout_ms > 0).then(Instant::now));
        // The wait runs without the screen's lock, which the exit path may
        // need to give the terminal back; only reading (with a wait for the rest
        // of a key, `KEY_SLICE` at most) and parsing hold it.
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms as u64);
        loop {
            let (fd, got, gone) = with_held(this, |h| {
                // Given back, the keys are the prompt's or the child's.
                if h.suspended {
                    return Ok((h.tty.as_raw_fd(), None, true));
                }
                let got = h.keys.take(&mut h.tty)?;
                Ok((h.tty.as_raw_fd(), got, h.keys.gone))
            })?;
            if got.is_some() {
                return Ok(NoneOr::from_option(got));
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Ok(NoneOr::None);
            }

            // A terminal gone reads as ready at once: the wait is slept out
            // rather than spun.
            if gone {
                std::thread::sleep(left);
                return Ok(NoneOr::None);
            }
            tty_readable(fd, left.min(KEY_SLICE));
        }
    }

    /// Give the terminal back: its modes, the main screen, and the process's
    /// stdout and stderr, to which everything captured is then written:
    /// stderr's only with `replay_stderr`, for a screen that writes what it
    /// showed itself (its output having been part of it); then stdout's
    /// too only where stdout is not the terminal, and the lines the
    /// captures still held as they stopped are returned, with their colour,
    /// for the screen to add. A no-op once released, returning none.
    fn release<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = true)] replay_stderr: bool,
    ) -> anyhow::Result<Vec<String>> {
        Ok(release_screen(generation_of(this)?, replay_stderr))
    }

    /// Interrupt as Ctrl+C does: SIGINT to this process's group, this
    /// process and the Bazel client with it, so the task is cancelled the way
    /// the user's own Ctrl+C cancels it (the CLI takes a signal it sent its
    /// own group as the terminal's).
    fn interrupt<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        with_held(this, |_| {
            // SAFETY: a signal to this process's own group.
            unsafe { libc::killpg(libc::getpgrp(), libc::SIGINT) };
            Ok(NoneType)
        })
    }

    /// Whether Ctrl+C interrupts (True, the default) or arrives from
    /// `key()` as `ctrl-c`: for a screen that stays up once its build is
    /// done, where an interrupt would cancel a task that has already ended.
    /// Off, Ctrl+Z and Ctrl+\ do not signal either: they arrive as `ctrl-z`
    /// and `ctrl-\`. The choice holds across a suspend: a resume sets the
    /// screen's modes again, this among them.
    fn interrupts<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] enabled: bool,
    ) -> anyhow::Result<NoneType> {
        with_held(this, |h| {
            h.cbreak.local_flags.set(LocalFlags::ISIG, enabled);
            // Given back, the terminal's modes are the prompt's or child's
            // until the resume sets the screen's.
            if h.suspended {
                return Ok(NoneType);
            }
            let set = termios::tcgetattr(&h.tty).and_then(|mut t| {
                t.local_flags.set(LocalFlags::ISIG, enabled);
                termios::tcsetattr(&h.tty, SetArg::TCSANOW, &t)
            });
            gone_is_fine(set.map_err(std::io::Error::from))
        })
    }

    /// Whether the terminal sends its wheel as `up` and `down` keys while it
    /// keeps the mouse (alternate scroll, `?1007`; on the alternate screen
    /// only): the wheel scrolls what the arrows do, and selecting text and
    /// clicking links stay the terminal's, with no modifier. Most terminals
    /// support it (iTerm2, Terminal.app, xterm, GNOME, Windows Terminal);
    /// where one does not, its wheel does what it does on an alternate
    /// screen. Off by default; `mouse(True)` takes the wheel over while on.
    /// `release()` puts it back as the terminal had it, which the first call
    /// asks the terminal (DECRQM; on in some, as in VTE's), else off.
    fn wheel_keys<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] enabled: bool,
    ) -> anyhow::Result<NoneType> {
        with_held(this, |h| {
            // Asked once a screen, before the first change.
            if WHEEL.load(Ordering::SeqCst) == WHEEL_UNTOUCHED {
                let was = alternate_scroll(&mut h.tty, &mut h.keys);
                WHEEL.store(
                    match was {
                        Some(true) => WHEEL_WAS_ON,
                        Some(false) => WHEEL_WAS_OFF,
                        None => WHEEL_ASKED,
                    },
                    Ordering::SeqCst,
                );
            }
            gone_is_fine(
                h.tty
                    .write_all(if enabled {
                        WHEEL_KEYS_ON
                    } else {
                        WHEEL_KEYS_OFF
                    })
                    .and_then(|()| h.tty.flush()),
            )
        })
    }

    /// Whether the terminal reports the mouse (True) or keeps it for itself
    /// (False, the default): reported, its wheel, the pointer's moves and
    /// its left button's presses, drags and releases arrive from `key()`, so
    /// the screen selects, lights and opens links itself; the terminal's own selection then
    /// takes a modifier it names (Shift, Option or Fn with the drag), and
    /// its wheel does not scroll past the screen. `release()` turns it off.
    /// For the wheel with the mouse left to the terminal, see `wheel_keys`.
    fn mouse<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] enabled: bool,
    ) -> anyhow::Result<NoneType> {
        with_held(this, |h| {
            h.mouse_on = enabled;
            // Inline, the mouse stays the terminal's (its scrollback and
            // selection), and is taken once on the alternate screen.
            if h.suspended || !h.alternate {
                return Ok(NoneType);
            }
            let set = if enabled { MOUSE_ON } else { MOUSE_OFF };
            gone_is_fine(h.tty.write_all(set).and_then(|()| h.tty.flush()))
        })
    }

    /// Whether a paste is still coming: its start read, its end not yet, so
    /// more `paste:` keys follow; False once it has ended, or the screen no
    /// longer holds the terminal.
    #[starlark(attribute)]
    fn pasting<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let generation = generation_of(this)?;
        Ok(HELD
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|h| h.generation == generation && h.keys.in_paste))
    }

    /// Whether this screen still holds the terminal.
    #[starlark(attribute)]
    fn held<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let generation = generation_of(this)?;
        Ok(lock_held()
            .as_ref()
            .is_some_and(|h| h.generation == generation))
    }
}

#[cfg(test)]
mod tests {
    use std::thread::JoinHandle;

    use super::fd::tests::private_pty;
    use super::*;

    /// A forced exit while a program has the terminal lent
    /// (`release_all` with a `LentQuiet` still held, its lend never ended)
    /// gives back the output held meanwhile: what the CLI wrote then
    /// reaches the terminal, and fd 1 is the terminal again. Run in a
    /// process of its own (`assert_passes_in_own_process!`), its fds 1 and
    /// 2 a pty.
    #[test]
    fn a_forced_exit_gives_back_the_output_held_while_lent() {
        crate::assert_passes_in_own_process!();
        let pty = private_pty();
        // SAFETY: fds 1 and 2 of this process alone made the pty's slave,
        // kept to put back for what the test says.
        let saved = unsafe {
            let saved = (libc::dup(1), libc::dup(2));
            libc::dup2(pty.slave.as_raw_fd(), 1);
            libc::dup2(pty.slave.as_raw_fd(), 2);
            saved
        };
        let quiet = quiet_while_lent(hold_writes()).expect("fds 1 and 2 captured");
        let _ = crate::out::write_std(1, b"HELD-WHILE-LENT\n");
        release_all();
        // SAFETY: isatty of fd 1.
        let tty = unsafe { libc::isatty(1) } == 1;
        let got = read_until(pty.master, "HELD-WHILE-LENT");
        drop(quiet);
        // SAFETY: putting back the descriptors kept above.
        unsafe {
            libc::dup2(saved.0, 1);
            libc::dup2(saved.1, 2);
        }
        assert!(tty, "fd 1 the terminal again");
        assert!(
            String::from_utf8_lossy(&got).contains("HELD-WHILE-LENT"),
            "{:?}",
            String::from_utf8_lossy(&got)
        );
    }

    /// What the pty's `master` reads until it has `what`, for at most 5s.
    fn read_until(master: OwnedFd, what: &str) -> Vec<u8> {
        let mut master = std::fs::File::from(master);
        let mut got = Vec::new();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !String::from_utf8_lossy(&got).contains(what) && Instant::now() < deadline {
            let mut fds = libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll of one descriptor this test owns.
            if unsafe { libc::poll(&mut fds, 1, 100) } > 0 {
                let mut buf = [0u8; 4096];
                match std::io::Read::read(&mut master, &mut buf) {
                    Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
        }
        got
    }

    /// A crash while a program has the terminal lent (no screen held) puts
    /// fds 1 and 2 back on the terminal, so its report reaches it rather
    /// than the capture's pipe. Run in a process of its own
    /// (`assert_passes_in_own_process!`), its fds 1 and 2 a pty.
    #[test]
    fn a_crash_while_lent_puts_the_terminal_back() {
        crate::assert_passes_in_own_process!();
        let pty = private_pty();
        // SAFETY: fds 1 and 2 of this process alone made the pty's slave,
        // kept to put back for what the test says.
        let saved = unsafe {
            let saved = (libc::dup(1), libc::dup(2));
            libc::dup2(pty.slave.as_raw_fd(), 1);
            libc::dup2(pty.slave.as_raw_fd(), 2);
            saved
        };
        let quiet = quiet_while_lent(hold_writes()).expect("fds 1 and 2 captured");
        crash::restore_terminal_after_crash();
        // SAFETY: isatty of fds 1 and 2, then a plain write to fd 2, as a
        // crash report is written.
        let tty = unsafe {
            let tty = (libc::isatty(1) == 1, libc::isatty(2) == 1);
            libc::write(2, b"CRASH-REPORT\n".as_ptr().cast(), 13);
            tty
        };
        let got = read_until(pty.master, "CRASH-REPORT");
        drop(quiet);
        // SAFETY: putting back the descriptors kept above.
        unsafe {
            libc::dup2(saved.0, 1);
            libc::dup2(saved.1, 2);
        }
        assert_eq!(tty, (true, true), "fds 1 and 2 the terminal again");
        assert!(
            String::from_utf8_lossy(&got).contains("CRASH-REPORT"),
            "{:?}",
            String::from_utf8_lossy(&got)
        );
    }

    /// A screen held inline never enters or leaves the alternate screen, nor
    /// clears what the terminal shows; given back, either kind puts back
    /// the cursor, wrapping, bracketed paste, the mouse and a synchronized
    /// update left open.
    #[test]
    fn an_inline_screen_keeps_the_main_screen() {
        let has = |bytes: &[u8], what: &[u8]| bytes.windows(what.len()).any(|w| w == what);
        assert!(!has(ENTER_INLINE, b"\x1b[?1049h") && !has(ENTER_INLINE, CLEAR));
        assert!(has(ENTER, b"\x1b[?1049h"));
        assert!(!has(leave(false), b"\x1b[?1049l"));
        assert!(has(leave(true), b"\x1b[?1049l"));
        for alternate in [false, true] {
            for put_back in [
                &b"\x1b[?25h"[..],
                b"\x1b[?7h",
                b"\x1b[?2004l",
                MOUSE_OFF,
                SYNC_END,
            ] {
                assert!(has(leave(alternate), put_back), "{alternate} {put_back:?}");
            }
        }
    }

    /// A seeded line's URL, linked as the screen's linker links it (no URL
    /// written out), reaches the feed as a link the screen can open.
    #[test]
    fn a_seeded_url_is_a_link_in_the_feed() {
        let mut linker = bazel::console::links::Linker::new(vec![std::env::temp_dir()])
            .with_files(bazel::console::links::FileLinks::none().written(false));
        let line = linker.link_written(b"Aspect CLI - https://aspect.build/go/cli");
        assert!(
            !String::from_utf8_lossy(&line).contains("<https"),
            "no URL written out"
        );
        let feed = Feed::default();
        feed.write(Source::Stderr, &[line, b"\n".to_vec()].concat());
        let got = feed.drain();
        assert_eq!(got.lines, ["Aspect CLI - https://aspect.build/go/cli"]);
        assert!(
            got.links[0]
                .iter()
                .any(|(_, _, url)| url == "https://aspect.build/go/cli"),
            "{:?}",
            got.links
        );
    }

    /// A take with the terminal never given up enters as it is; one after a
    /// release (a program had the terminal) first pops the kitty keyboard
    /// mode and puts the cursor keys and keypad back, alternate or inline.
    #[test]
    fn a_take_after_the_terminal_was_given_up_resets_the_key_modes() {
        assert_eq!(entering(true, false), ENTER);
        assert_eq!(entering(false, false), ENTER_INLINE);
        assert_eq!(
            entering(true, true),
            [b"\x1b[<u\x1b[?1l\x1b>".as_slice(), ENTER].concat()
        );
        assert_eq!(
            entering(false, true),
            [b"\x1b[<u\x1b[?1l\x1b>".as_slice(), ENTER_INLINE].concat()
        );
    }

    /// A terminal gone (its pty master closed) neither fails a write nor a
    /// key read: what a hangup leaves a screen with.
    #[test]
    fn a_hung_up_terminal_is_no_error() {
        let pty = private_pty();
        drop(pty.master);
        let mut tty = std::fs::File::from(pty.slave);
        let wrote = std::io::Write::write_all(&mut tty, b"frame");
        assert!(gone_is_fine(wrote).is_ok());
        let mut buf = [0u8; 8];
        match std::io::Read::read(&mut tty, &mut buf) {
            Ok(0) => {}
            Ok(n) => panic!("read {n} bytes from a closed terminal"),
            Err(e) => assert!(hung_up(&e), "{e}"),
        }
    }

    /// `std.term.dump_lines` is the dump's size, read where AXL has no
    /// `ctx`: a module's top level.
    #[test]
    fn the_dump_size_is_read_at_the_top_level() {
        assert_eq!(
            crate::axl_eval!("x = std.term.dump_lines\nx").unwrap(),
            DUMP_LINES.to_string()
        );
    }

    /// `std.term.width` and `std.term.fit` are the namespace's functions,
    /// `fit`'s width by position or by name.
    #[test]
    fn width_and_fit_are_read_at_the_top_level() {
        assert_eq!(crate::axl_eval!("std.term.width('⚠️ x')").unwrap(), "4");
        assert_eq!(
            crate::axl_eval!("std.term.fit('a✅b', 3) == 'a… '").unwrap(),
            "True"
        );
        assert_eq!(
            crate::axl_eval!("std.term.fit('ab', width = -1)").unwrap(),
            "\"\""
        );
    }

    /// The tests that put a screen in [`HELD`], or set what its release
    /// resets ([`WHEEL`]), one at a time.
    pub(super) static SCREEN_TESTS: Mutex<()> = Mutex::new(());

    /// A test's screen, put in [`HELD`] as a take would, and the threads
    /// reading what its release writes, cleaned up however the test ends.
    /// The cleanup starts the terminal's output again
    /// ([`Self::resume_output`]), reads every destination the release
    /// could still be stuck writing to and the test has not read, waits (5 s
    /// at most) for the release to end, releases the screen itself if no
    /// release took it, and stops and joins the readers. Each read end has
    /// one reader at most: two on one end could each see it readable, one
    /// take the bytes and the other block for good.
    struct ScreenTest {
        generation: u64,
        /// The screen's terminal, for [`Self::stall_output`] and
        /// [`Self::resume_output`].
        tty: File,
        /// The destinations' read ends (a pty's master, a pipe's) not read
        /// yet, by their place in `hold`'s `stuck_on`.
        stuck_on: Vec<Option<OwnedFd>>,
        readers: Vec<(Arc<std::sync::atomic::AtomicBool>, JoinHandle<()>)>,
        _one: MutexGuard<'static, ()>,
    }

    impl ScreenTest {
        /// A screen of `generation` on `tty`: its modes set, `before` kept
        /// to restore, and stdout's capture `stdout`, if any (stderr is not
        /// captured). A release may get stuck writing to the read ends in
        /// `stuck_on` until the test reads them ([`Self::read`]).
        fn hold(
            generation: u64,
            tty: &File,
            before: &Termios,
            stdout: Option<Redirect>,
            stuck_on: Vec<OwnedFd>,
        ) -> ScreenTest {
            let one = SCREEN_TESTS.lock().unwrap_or_else(|p| p.into_inner());
            let test = ScreenTest {
                generation,
                tty: tty.try_clone().unwrap(),
                stuck_on: stuck_on.into_iter().map(Some).collect(),
                readers: vec![],
                _one: one,
            };
            let mut cbreak = before.clone();
            cbreak
                .local_flags
                .remove(LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::IEXTEN);
            termios::tcsetattr(tty, SetArg::TCSANOW, &cbreak).unwrap();
            let mut held = lock_held();
            assert!(held.is_none(), "a screen is held already");
            *held = Some(Held {
                generation,
                tty: tty.try_clone().unwrap(),
                saved_termios: before.clone(),
                cbreak,
                stdout,
                stderr: None,
                last_frame: LastFrame::Text(vec![]),
                frame_size: None,
                shows_last_rows: false,
                last_full_draw: Instant::now(),
                mouse_on: false,
                suspended: false,
                suspends: 0,
                alternate: true,
                capture: Arc::new(Feed::default()),
                keys: Keys::default(),
            });
            test
        }

        /// A screen of `generation` held on a new pty's slave, its terminal
        /// stalled ([`Self::stall_output`]) and its master the one
        /// destination a release gets stuck on (`stuck_on[0]`); with the
        /// slave and its modes from before the screen.
        fn stalled(generation: u64) -> (ScreenTest, File, Termios) {
            let pty = private_pty();
            let tty = File::from(pty.slave);
            let before = termios::tcgetattr(&tty).unwrap();
            let test = ScreenTest::hold(generation, &tty, &before, None, vec![pty.master]);
            test.stall_output();
            (test, tty, before)
        }

        /// The terminal made to take no output, so a release's write to it
        /// blocks until [`Self::read`]: its output stopped
        /// (`tcflow(TCOOFF)`), then filled ([`fill`]). Each alone can let the
        /// write through. A Linux pty moves what was written into its
        /// master's queue on a kernel worker, which may run after `fill`
        /// found the pty full and make room again; a macOS one queues a
        /// stopped terminal's output until its queue is full.
        fn stall_output(&self) {
            termios::tcflow(&self.tty, termios::FlowArg::TCOOFF).unwrap();
            fill(&self.tty);
        }

        /// The terminal's output started again ([`Self::stall_output`]); a
        /// no-op when it was not stopped.
        fn resume_output(&self) {
            let _ = termios::tcflow(&self.tty, termios::FlowArg::TCOON);
        }

        /// Start the terminal's output again ([`Self::resume_output`]), and
        /// read `hold`'s `stuck_on[which]` from now until the cleanup, unless
        /// it is being read already.
        fn read(&mut self, which: usize) {
            self.resume_output();
            let Some(from) = self.stuck_on[which].take() else {
                return;
            };
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reading = {
                let stop = stop.clone();
                let mut from = File::from(from);
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while !stop.load(Ordering::SeqCst) {
                        if pipe_readable(from.as_raw_fd(), Duration::from_millis(10))
                            && !matches!(std::io::Read::read(&mut from, &mut buf), Ok(n) if n > 0)
                        {
                            break;
                        }
                    }
                })
            };
            self.readers.push((stop, reading));
        }
    }

    impl Drop for ScreenTest {
        fn drop(&mut self) {
            self.resume_output();
            for which in 0..self.stuck_on.len() {
                self.read(which);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Some(held) = lock_until(&HELD, deadline) {
                if held
                    .as_ref()
                    .is_some_and(|h| h.generation == self.generation)
                {
                    let _ = release(held, true, None, &mut Order::none());
                    break;
                }
                if RELEASING.load(Ordering::SeqCst) == 0 || Instant::now() >= deadline {
                    break;
                }
                drop(held);
                std::thread::sleep(Duration::from_millis(1));
            }
            for (stop, _) in &self.readers {
                stop.store(true, Ordering::SeqCst);
            }
            for (_, reading) in self.readers.drain(..) {
                let _ = reading.join();
            }
        }
    }

    /// `file` (a pipe's write end, a pty's slave) written to until it takes
    /// no more for now: a write that blocks on a pipe waits for its reader;
    /// a pty may take more without one ([`ScreenTest::stall_output`]).
    fn fill(file: &File) {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let flags = OFlag::from_bits_truncate(fcntl(file, FcntlArg::F_GETFL).unwrap());
        fcntl(file, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).unwrap();
        let mut filler = file;
        while filler.write(&[b'x'; 256]).is_ok() {}
        fcntl(file, FcntlArg::F_SETFL(flags)).unwrap();
    }

    /// Until a release on another thread has begun: [`HELD`] holds no
    /// screen, or has been locked throughout twice [`RELEASE_DRAIN`], which
    /// is the release stuck giving the terminal back: a release that writes
    /// waits at most [`RELEASE_DRAIN`] under it (its drain), and what else
    /// locks it (a spawn asking whether a screen holds the terminal, a
    /// forwarder) lets go at once. Whether the release is stuck, rather than
    /// through giving the terminal back.
    fn wait_for_the_release() -> bool {
        const STUCK: Duration = RELEASE_DRAIN.saturating_mul(2);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut locked_since = None;
        loop {
            match HELD.try_lock() {
                Ok(h) if h.is_none() => return false,
                Err(TryLockError::Poisoned(p)) if p.get_ref().is_none() => return false,
                Err(TryLockError::WouldBlock) => {
                    if locked_since.get_or_insert_with(Instant::now).elapsed() >= STUCK {
                        return true;
                    }
                }
                _ => locked_since = None,
            }
            assert!(Instant::now() < deadline, "the release never began");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// [`wait_for_the_release`], failing the test unless the release is
    /// stuck on the stalled terminal ([`ScreenTest::stall_output`]).
    fn wait_for_the_stuck_release() {
        assert!(
            wait_for_the_release(),
            "the release went through the stalled terminal"
        );
    }

    /// A thread claiming `tty` as a take does ([`claim`]), sending on the
    /// returned channel once it has, and returning the modes it saved.
    fn claiming(tty: &File) -> (std::sync::mpsc::Receiver<()>, JoinHandle<Termios>) {
        let (claimed, was_claimed) = std::sync::mpsc::channel();
        let tty = tty.try_clone().unwrap();
        let taking = std::thread::spawn(move || {
            let (held, saved) = claim(&tty, || true).unwrap();
            drop(held);
            let _ = claimed.send(());
            saved
        });
        (was_claimed, taking)
    }

    /// A take on another thread while a release gives the terminal back
    /// saves the terminal's own modes, not the screen's, and so leaves them
    /// on its own release. The release is stopped as it begins writing to
    /// the terminal, which takes no output ([`ScreenTest::stall_output`]),
    /// and the pty is read once the take has claimed the terminal, or
    /// waited for it.
    #[test]
    fn a_take_during_a_release_saves_the_terminals_own_modes() {
        // Apart from every take's and the crash tests' generations.
        let generation = u64::MAX - 1;
        let (mut test, tty, before) = ScreenTest::stalled(generation);
        assert!(before.local_flags.contains(LocalFlags::ECHO));

        let releasing = std::thread::spawn(move || release_screen(generation, true));
        wait_for_the_stuck_release();
        let (was_claimed, taking) = claiming(&tty);
        // A take that does not wait for the release claims the terminal in
        // this time, with the release stuck before its mode restore.
        let _ = was_claimed.recv_timeout(Duration::from_millis(500));
        test.read(0);
        let released = releasing.join();
        let saved = taking.join();

        assert!(released.is_ok(), "the release panicked");
        let saved = saved.expect("the take panicked");
        // The kernel may add PENDIN on the switch back to canonical input.
        assert_eq!(
            saved.local_flags - LocalFlags::PENDIN,
            before.local_flags - LocalFlags::PENDIN,
            "the take saved the screen's modes as the terminal's"
        );
        assert_eq!(
            termios::tcgetattr(&tty).unwrap().local_flags - LocalFlags::PENDIN,
            before.local_flags - LocalFlags::PENDIN
        );
    }

    /// Nothing sees the screen gone (a panic's release, a child spawned
    /// with the terminal) before its release has given the terminal back:
    /// [`HELD`], taken during a release stuck before its mode restore, is
    /// had only once the modes are back.
    #[test]
    fn the_screen_is_seen_gone_only_with_the_terminal_given_back() {
        let generation = u64::MAX - 3;
        let (mut test, tty, before) = ScreenTest::stalled(generation);

        let releasing = std::thread::spawn(move || release_screen(generation, true));
        wait_for_the_stuck_release();
        let observing = {
            let tty = tty.try_clone().unwrap();
            std::thread::spawn(move || {
                let held = lock_held();
                (
                    held.is_none(),
                    termios::tcgetattr(&tty).unwrap().local_flags,
                )
            })
        };
        // An observer not held off sees the screen gone in this time.
        std::thread::sleep(Duration::from_millis(300));
        test.read(0);
        let released = releasing.join();
        let observed = observing.join();

        assert!(released.is_ok(), "the release panicked");
        let (gone, modes) = observed.expect("the observer panicked");
        assert!(gone, "the screen is still held after its release");
        // The kernel may add PENDIN on the switch back to canonical input.
        assert_eq!(
            modes - LocalFlags::PENDIN,
            before.local_flags - LocalFlags::PENDIN,
            "the screen was seen gone before its modes were restored"
        );
    }

    /// A take waits for a release to write what its screen captured: the
    /// release's replay to a stdout nobody reads holds the take off until
    /// the test reads it, so no new screen captures stdout under the replay.
    #[test]
    fn a_take_waits_for_a_release_to_replay() {
        let pty = private_pty();
        let tty = File::from(pty.slave);
        let before = termios::tcgetattr(&tty).unwrap();
        let (read, write) = super::fd::tests::private_pipe();
        let write = File::from(write);
        fill(&write);
        let capture = Arc::new(Feed::default());
        let stdout =
            Redirect::new(write.as_raw_fd(), capture.clone(), Source::Stdout, false).unwrap();
        (&write).write_all(b"captured\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while capture.drain().lines.is_empty() {
            assert!(Instant::now() < deadline, "nothing was captured");
            std::thread::sleep(Duration::from_millis(1));
        }
        let generation = u64::MAX - 2;
        let mut test = ScreenTest::hold(
            generation,
            &tty,
            &before,
            Some(stdout),
            vec![pty.master, read],
        );
        test.read(0);

        let releasing = std::thread::spawn(move || release_screen(generation, true));
        wait_for_the_release();
        let (was_claimed, taking) = claiming(&tty);
        assert!(
            was_claimed
                .recv_timeout(Duration::from_millis(300))
                .is_err(),
            "the take claimed the terminal during the release's replay"
        );
        test.read(1);
        let released = releasing.join();
        let saved = taking.join();

        assert!(released.is_ok(), "the release panicked");
        // The kernel may add PENDIN on the switch back to canonical input.
        assert_eq!(
            saved.expect("the take panicked").local_flags - LocalFlags::PENDIN,
            before.local_flags - LocalFlags::PENDIN
        );
    }

    /// `release_all` returns while a release is stuck giving back a
    /// terminal that takes no output: it gives up on the screen's lock and
    /// restores the terminal as the crash path does, writing only when the
    /// terminal is ready.
    #[test]
    fn release_all_returns_while_a_release_is_stuck_on_the_terminal() {
        let generation = u64::MAX - 4;
        let (mut test, tty, before) = ScreenTest::stalled(generation);
        let _crash = super::crash::tests::CRASH_TESTS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // As the take publishes it.
        super::crash::remember_for_crash(generation, tty.as_raw_fd(), &before, 1, 2, true);

        let releasing = std::thread::spawn(move || release_screen(generation, true));
        wait_for_the_stuck_release();
        let (ended, has_ended) = std::sync::mpsc::channel();
        let exiting = std::thread::spawn(move || {
            let _ = ended.send(release_all());
        });
        let got = has_ended.recv_timeout(Duration::from_secs(3));
        let modes = termios::tcgetattr(&tty).unwrap().local_flags;
        test.read(0);
        let released = releasing.join();
        let exited = exiting.join();

        let got = got.expect("release_all did not return within 3 s");
        assert!(got, "release_all found no screen to give back");
        assert!(released.is_ok() && exited.is_ok(), "a release panicked");
        // The kernel may add PENDIN on the switch back to canonical input.
        let set = LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::IEXTEN;
        assert_eq!(
            modes & set,
            before.local_flags & set,
            "the fallback restored no modes"
        );
    }

    #[test]
    fn a_frame_is_one_synchronized_update() {
        assert_eq!(synchronized(b"ab"), b"\x1b[?2026hab\x1b[?2026l");
        // One cut short is closed when the terminal is given back.
        assert!(LEAVE.starts_with(SYNC_END));
        // The pointer's shape back to the terminal's, however left.
        for leaving in [LEAVE, LEAVE_INLINE] {
            assert!(leaving.windows(14).any(|w| w == b"\x1b]22;default\x1b\\"));
        }
    }

    /// `tty`'s size set to `cols` by `rows`.
    fn set_size(tty: &File, cols: u16, rows: u16) {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ from a live winsize, on a pty this test owns.
        assert_eq!(
            unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCSWINSZ as _, &size) },
            0
        );
    }

    /// What `master` has to read now: what arrives until none has for
    /// 100 ms.
    fn read_now(master: &mut File) -> Vec<u8> {
        let mut got = vec![];
        let mut buf = [0u8; 4096];
        while pipe_readable(master.as_raw_fd(), Duration::from_millis(100)) {
            match std::io::Read::read(master, &mut buf) {
                Ok(n @ 1..) => got.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        got
    }

    /// A frame drawn as rows on a held screen ([`draw_rows`]) reaches the
    /// terminal as one synchronized update, its prefix first: every row on
    /// the first draw, when asked (`full`), after a resize, at the new
    /// height, and once [`FULL_REDRAW_AFTER`] has gone by since every row
    /// was last written; else only the rows that changed, and nothing at
    /// all for a frame unchanged, which leaves the screen in sync for the
    /// next. While the screen is given back nothing is written, the rows
    /// kept for a resume to draw whole, and the next draw writes every row.
    #[test]
    fn a_draw_writes_only_the_rows_that_changed() {
        let pty = private_pty();
        let tty = File::from(pty.slave);
        set_size(&tty, 20, 4);
        let before = termios::tcgetattr(&tty).unwrap();
        let _test = ScreenTest::hold(u64::MAX - 5, &tty, &before, None, vec![]);
        let mut master = File::from(pty.master);
        let rows = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let mut draw = |texts: &[&str], prefix: &str, full: bool| {
            draw_rows(lock_held().as_mut().unwrap(), rows(texts), prefix, full).unwrap();
            read_now(&mut master)
        };
        let all = |texts: &[&str], height| synchronized(&rows_bytes(None, &rows(texts), height));
        let age = |by: Duration| {
            let mut held = lock_held();
            let h = held.as_mut().unwrap();
            h.last_full_draw -= by;
        };

        assert_eq!(draw(&["a", "b"], "", false), all(&["a", "b"], 4));
        assert_eq!(
            draw(&["a", "B"], "\x1b]22;pointer\x1b\\", false),
            synchronized(b"\x1b]22;pointer\x1b\\\x1b[2;1H\x1b[0m\x1b[KB\x1b[4;1H")
        );
        assert_eq!(draw(&["a", "B"], "", false), b"");
        assert_eq!(
            draw(&["A", "B"], "", false),
            synchronized(b"\x1b[1;1H\x1b[0m\x1b[KA\x1b[4;1H")
        );
        assert_eq!(draw(&["A", "B"], "", true), all(&["A", "B"], 4));
        age(FULL_REDRAW_AFTER - Duration::from_secs(1));
        assert_eq!(draw(&["A", "B"], "", false), b"");
        age(Duration::from_secs(1));
        assert_eq!(draw(&["A", "B"], "", false), all(&["A", "B"], 4));
        assert_eq!(draw(&["A", "B"], "", false), b"");
        set_size(&tty, 20, 3);
        assert_eq!(
            draw(&["A", "B", "c", "d"], "", false),
            all(&["A", "B", "c"], 3)
        );

        lock_held().as_mut().unwrap().suspended = true;
        assert_eq!(draw(&["x", "y"], "\x1b]52;c;eA==\x07", false), b"");
        {
            let held = lock_held();
            let h = held.as_ref().unwrap();
            assert_eq!(
                h.last_frame.full_bytes(3),
                rows_bytes(None, &rows(&["x", "y"]), 3)
            );
        }
        lock_held().as_mut().unwrap().suspended = false;
        assert_eq!(draw(&["x", "y"], "", false), all(&["x", "y"], 3));
    }

    /// A screen taken back after it was given back ([`enter_and_redraw`])
    /// draws its last rows whole after its modes when the terminal is still
    /// the size they were drawn at, and the next draw writes only what
    /// changed since. At another size it draws nothing, after a frame
    /// written whole (`write()`) it draws that frame, inline it draws
    /// nothing, and where its write fails the terminal shows nothing known:
    /// in each, the next draw writes every row.
    #[test]
    fn a_resume_draws_the_last_rows_once() {
        let pty = private_pty();
        let tty = File::from(pty.slave);
        set_size(&tty, 20, 4);
        let before = termios::tcgetattr(&tty).unwrap();
        let _test = ScreenTest::hold(u64::MAX - 6, &tty, &before, None, vec![]);
        let mut master = File::from(pty.master);
        let rows = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let all = |texts: &[&str], height| synchronized(&rows_bytes(None, &rows(texts), height));
        let mut draw = |texts: &[&str]| {
            draw_rows(lock_held().as_mut().unwrap(), rows(texts), "", false).unwrap();
            read_now(&mut master)
        };
        let resume = || enter_and_redraw(lock_held().as_mut().unwrap(), b"ENTER".to_vec());
        let after = |bytes: &[u8]| [b"ENTER".as_slice(), bytes].concat();

        assert_eq!(draw(&["a", "b"]), all(&["a", "b"], 4));
        resume();
        assert_eq!(draw(&["a", "B"]), {
            let mut want = after(&all(&["a", "b"], 4));
            want.extend(synchronized(b"\x1b[2;1H\x1b[0m\x1b[KB\x1b[4;1H"));
            want
        });

        set_size(&tty, 20, 3);
        resume();
        assert_eq!(draw(&["a", "B"]), {
            let mut want = after(b"");
            want.extend(all(&["a", "B"], 3));
            want
        });

        {
            let mut held = lock_held();
            let h = held.as_mut().unwrap();
            h.last_frame = LastFrame::Text(b"text".to_vec());
        }
        resume();
        assert_eq!(draw(&["a", "B"]), {
            let mut want = after(&synchronized(b"text"));
            want.extend(all(&["a", "B"], 3));
            want
        });

        // A write that fails: the screen's terminal opened read-only.
        use std::os::unix::fs::OpenOptionsExt;
        // SAFETY: ttyname of a pty this test owns, read before any other
        // call could overwrite its buffer.
        let name = unsafe { std::ffi::CStr::from_ptr(libc::ttyname(tty.as_raw_fd())) }
            .to_str()
            .unwrap()
            .to_string();
        let read_only = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&name)
            .unwrap();
        let real = std::mem::replace(&mut lock_held().as_mut().unwrap().tty, read_only);
        resume();
        lock_held().as_mut().unwrap().tty = real;
        assert_eq!(draw(&["a", "B"]), all(&["a", "B"], 3));

        lock_held().as_mut().unwrap().alternate = false;
        resume();
        assert_eq!(draw(&["a", "B"]), {
            let mut want = after(b"");
            want.extend(all(&["a", "B"], 3));
            want
        });
    }
}
