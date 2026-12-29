use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

use allocative::Allocative;
use derive_more::Display;

use starlark::StarlarkResultExt;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::Trace;
use starlark::values::ValueLike;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;

use fswatch::WatchConfig;

pub(crate) fn duration_ms(value: i32, what: &str) -> anyhow::Result<u64> {
    value
        .try_into()
        .map_err(|_| anyhow::anyhow!("fs.watch {what} must not be negative: {value}"))
}

/// A live recursive file watch. Poll with `try_pop()`; drop pending noise
/// (e.g. changes caused by our own build) with `drain()`; `pending()` says
/// whether a change is pending; stop it with `close()`.
#[derive(Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<fs.Watch>")]
pub struct Watch {
    #[allocative(skip)]
    inner: RefCell<Box<dyn fswatch::Subscription>>,
    /// The watched root; event paths are reported relative to it.
    #[allocative(skip)]
    root: std::path::PathBuf,
    /// Whether `close()` has stopped it.
    #[allocative(skip)]
    closed: std::cell::Cell<bool>,
}

impl Watch {
    /// Start watching `root`. `root` and every `ignore` prefix must be
    /// absolute: the backends match events (which carry absolute paths)
    /// against them, so a relative one would never match: a silent no-op for
    /// an ignore prefix, a broken watch for the root.
    pub(crate) fn new(
        root: String,
        ignore: Vec<String>,
        debounce_ms: u64,
        max_delay_ms: u64,
    ) -> anyhow::Result<Self> {
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err(anyhow::anyhow!(
                "fs.watch root must be absolute: {}",
                root.display()
            ));
        }
        let mut ignore_prefixes = Vec::with_capacity(ignore.len());
        for prefix in ignore {
            let prefix = PathBuf::from(prefix);
            if !prefix.is_absolute() {
                return Err(anyhow::anyhow!(
                    "fs.watch ignore prefix must be absolute: {}",
                    prefix.display()
                ));
            }
            ignore_prefixes.push(prefix);
        }
        let mut config = WatchConfig::new(root.clone());
        config.ignore_prefixes = ignore_prefixes;
        config.debounce = Duration::from_millis(debounce_ms);
        config.max_delay = Duration::from_millis(max_delay_ms);
        Ok(Watch {
            inner: RefCell::new(fswatch::watch(fswatch::Backend::default(), config)?),
            root,
            closed: std::cell::Cell::new(false),
        })
    }
}

impl Drop for Watch {
    /// Stop the watch, unless `close()` already has, on a thread of its own,
    /// which the process's exit does not wait for. Stopping can block: on
    /// macOS, notify's drop joins its FSEvents thread, which waits in
    /// `FSEventStreamStop` on fseventsd, seconds at a time when it is busy. The watch goes with the task's
    /// heap, after the task has ended, so a wait there would hold up the
    /// exit; a Ctrl-C on a `--watch` session would then run past the exit
    /// window and exit 130 instead of with the session's result.
    ///
    /// A process that exits before that thread has run leaves the stop
    /// undone: the OS ends an in-process watcher with the process, but the
    /// watchman backend's `watchman --persistent` client is a child process
    /// of its own, killed by that stop, and may outlive the CLI. Its stdin
    /// and stdout are pipes to the CLI, which the CLI's exit closes under it.
    fn drop(&mut self) {
        if !self.closed.get() {
            stop_in_background(std::mem::replace(self.inner.get_mut(), Box::new(Stopped)));
        }
    }
}

/// Stop `inner` on a thread of its own (see [`Watch`]'s `Drop`).
fn stop_in_background(inner: Box<dyn fswatch::Subscription>) {
    let stopping = std::thread::Builder::new()
        .name("fs-watch-stop".into())
        .spawn(move || drop(inner));
    if let Err(e) = stopping {
        tracing::debug!("stopping an fs.watch inline: {e}");
    }
}

/// What a [`Watch`] holds once its subscription has gone to be stopped.
struct Stopped;

impl fswatch::Subscription for Stopped {
    fn try_recv(&mut self) -> Result<Option<fswatch::ChangeBatch>, fswatch::WatchError> {
        Ok(None)
    }

    fn drain(&mut self) {}

    fn pending(&self) -> bool {
        false
    }
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<fs.Watch>")
    }
}

impl<'v> values::AllocValue<'v> for Watch {
    fn alloc_value(self, heap: Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "fs.Watch")]
impl<'v> values::StarlarkValue<'v> for Watch {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("watch_methods", watch_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
pub(crate) fn watch_methods(registry: &mut MethodsBuilder) {
    /// Non-blocking poll. Returns a batch once pending changes have settled
    /// for the debounce window (or the max delay elapsed), otherwise None.
    ///
    /// A batch has `events` (a list) and `rescan` (a bool). Each event is one
    /// of three types (`fs.watch.CreatedEvent`, `fs.watch.ModifiedEvent`,
    /// `fs.watch.RemovedEvent`), carrying `path`, relative to the watched
    /// root (`""` for a change to the root directory itself). Discriminate
    /// them with the global `std.fs.watch` type constants and `isinstance`.
    /// The three kinds are the shared vocabulary both backends map their
    /// native events into.
    ///
    /// `rescan` True means the watcher dropped events and lost track (the OS
    /// event queue overflowed, a volume was mounted or unmounted under the
    /// root, or watchman restarted / handed us a fresh instance): `events`
    /// is then not a complete list, so the caller must
    /// assume anything under the root may have changed and re-scan from
    /// scratch rather than trusting the batch.
    fn try_pop<'v>(
        this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let watch = this.downcast_ref_err::<Watch>().into_anyhow_result()?;
        let batch = watch.inner.borrow_mut().try_recv()?;
        Ok(match batch {
            None => values::Value::new_none(),
            Some(batch) => {
                let events = heap.alloc(values::list::AllocList(batch.changes.into_iter().map(
                    |change| {
                        // Report paths relative to the watched root; the
                        // backends emit absolute paths under it.
                        let path = change
                            .path
                            .strip_prefix(&watch.root)
                            .unwrap_or(&change.path)
                            .to_string_lossy()
                            .into_owned();
                        match change.kind {
                            fswatch::ChangeKind::Created => heap.alloc(WatchCreated { path }),
                            fswatch::ChangeKind::Modified => heap.alloc(WatchModified { path }),
                            fswatch::ChangeKind::Removed => heap.alloc(WatchRemoved { path }),
                        }
                    },
                )));
                heap.alloc(WatchBatch {
                    events,
                    rescan: values::Value::new_bool(batch.rescan),
                })
            }
        })
    }

    /// Whether a change is pending, settled or not: reported since the last
    /// batch `try_pop` returned or the last `drain`. A watcher with
    /// idle-time work runs it only while this is False, so the work never
    /// runs ahead of a change the watch has received. A change already on
    /// disk that the OS or watchman has not reported yet does not count, so
    /// this can be False while such a change is on its way.
    ///
    /// True is no promise of a batch: on an APFS volume a late report of a
    /// change made before the watch started or last drained reads True
    /// until `try_pop` takes it, drops it and returns None, and then False.
    fn pending<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let watch = this.downcast_ref_err::<Watch>().into_anyhow_result()?;
        Ok(watch.inner.borrow().pending())
    }

    /// Discard every pending change accumulated so far.
    fn drain<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let watch = this.downcast_ref_err::<Watch>().into_anyhow_result()?;
        watch.inner.borrow_mut().drain();
        Ok(NoneType)
    }

    /// Stop the watch and release what it holds: the OS watches and their
    /// thread, or watchman's `--persistent` client. Returns at once; the
    /// stop finishes on a thread of its own, as stopping can take seconds.
    /// A closed watch pops None, drains nothing and has nothing pending;
    /// closing it again does nothing.
    fn close<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let watch = this.downcast_ref_err::<Watch>().into_anyhow_result()?;
        if !watch.closed.replace(true) {
            stop_in_background(std::mem::replace(
                &mut *watch.inner.borrow_mut(),
                Box::new(Stopped),
            ));
        }
        Ok(NoneType)
    }
}

#[derive(Debug, Clone, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<fs.WatchBatch rescan:{rescan}>")]
pub struct WatchBatch<'v> {
    events: values::Value<'v>,
    rescan: values::Value<'v>,
}

#[starlark_value(type = "fs.WatchBatch")]
impl<'v> values::StarlarkValue<'v> for WatchBatch<'v> {
    fn get_attr(&self, attr: &str, _: Heap<'v>) -> Option<values::Value<'v>> {
        match attr {
            "events" => Some(self.events),
            "rescan" => Some(self.rescan),
            _ => None,
        }
    }
    fn dir_attr(&self) -> Vec<String> {
        vec!["events".into(), "rescan".into()]
    }
}

impl<'v> values::AllocValue<'v> for WatchBatch<'v> {
    fn alloc_value(self, heap: values::Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

// One watch-event type per change kind, so the kind is the value's type rather
// than a stringly-typed field. Registered as global type constants under
// `std.fs.watch` (see `std::register_globals`). Written out rather than
// macro-generated because the kinds are expected to diverge with
// kind-specific fields.

#[derive(Debug, Clone, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<fs.watch.CreatedEvent path:{path}>")]
pub(crate) struct WatchCreated {
    path: String,
}

#[starlark_value(type = "fs.watch.CreatedEvent")]
impl<'v> values::StarlarkValue<'v> for WatchCreated {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<values::Value<'v>> {
        (attr == "path").then(|| heap.alloc_str(&self.path).to_value())
    }
    fn dir_attr(&self) -> Vec<String> {
        vec!["path".into()]
    }
}

starlark_simple_value!(WatchCreated);

#[derive(Debug, Clone, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<fs.watch.ModifiedEvent path:{path}>")]
pub(crate) struct WatchModified {
    path: String,
}

#[starlark_value(type = "fs.watch.ModifiedEvent")]
impl<'v> values::StarlarkValue<'v> for WatchModified {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<values::Value<'v>> {
        (attr == "path").then(|| heap.alloc_str(&self.path).to_value())
    }
    fn dir_attr(&self) -> Vec<String> {
        vec!["path".into()]
    }
}

starlark_simple_value!(WatchModified);

#[derive(Debug, Clone, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<fs.watch.RemovedEvent path:{path}>")]
pub(crate) struct WatchRemoved {
    path: String,
}

#[starlark_value(type = "fs.watch.RemovedEvent")]
impl<'v> values::StarlarkValue<'v> for WatchRemoved {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<values::Value<'v>> {
        (attr == "path").then(|| heap.alloc_str(&self.path).to_value())
    }
    fn dir_attr(&self) -> Vec<String> {
        vec!["path".into()]
    }
}

starlark_simple_value!(WatchRemoved);

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// A subscription whose stop holds until `release` is sent, then sets
    /// `stopped`.
    struct HeldStop {
        release: std::sync::mpsc::Receiver<()>,
        stopped: Arc<AtomicBool>,
    }

    impl fswatch::Subscription for HeldStop {
        fn try_recv(&mut self) -> Result<Option<fswatch::ChangeBatch>, fswatch::WatchError> {
            Ok(None)
        }

        fn drain(&mut self) {}

        fn pending(&self) -> bool {
            false
        }
    }

    impl Drop for HeldStop {
        fn drop(&mut self) {
            let _ = self.release.recv_timeout(Duration::from_secs(60));
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    /// Dropping a watch returns while its backend is still stopping, and
    /// the stop then finishes on its own.
    #[test]
    fn dropping_a_watch_does_not_wait_for_its_stop() {
        let (release, held) = std::sync::mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        drop(super::Watch {
            inner: std::cell::RefCell::new(Box::new(HeldStop {
                release: held,
                stopped: stopped.clone(),
            })),
            root: std::path::PathBuf::from("/"),
            closed: std::cell::Cell::new(false),
        });
        assert!(
            !stopped.load(Ordering::SeqCst),
            "the drop waited for the stop"
        );
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !stopped.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the stop never finished");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `close()` returns while the backend is still stopping, the stop then
    /// finishes, releasing it, and the closed watch pops nothing; a second
    /// close does nothing.
    #[test]
    fn closing_a_watch_releases_its_backend_without_waiting() {
        let (release, held) = std::sync::mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let watch = super::Watch {
            inner: std::cell::RefCell::new(Box::new(HeldStop {
                release: held,
                stopped: stopped.clone(),
            })),
            root: std::path::PathBuf::from("/"),
            closed: std::cell::Cell::new(false),
        };
        starlark::environment::Module::with_temp_heap(|module| {
            let value = module.heap().alloc(watch);
            let close = || {
                let mut eval = starlark::eval::Evaluator::new(&module);
                let method = value.get_attr_error("close", module.heap()).unwrap();
                eval.eval_function(method, &[], &[]).unwrap();
            };
            close();
            assert!(
                !stopped.load(Ordering::SeqCst),
                "the close waited for the stop"
            );
            release.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            while !stopped.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "the stop never finished");
                std::thread::sleep(Duration::from_millis(10));
            }
            let watch = starlark::values::ValueLike::downcast_ref::<super::Watch>(value).unwrap();
            assert!(watch.inner.borrow_mut().try_recv().unwrap().is_none());
            close();
            starlark::Result::Ok(())
        })
        .unwrap();
    }

    /// A subscription holding one change while `pending` is set.
    struct OneChange {
        pending: Arc<AtomicBool>,
    }

    impl fswatch::Subscription for OneChange {
        fn try_recv(&mut self) -> Result<Option<fswatch::ChangeBatch>, fswatch::WatchError> {
            Ok(self
                .pending
                .swap(false, Ordering::SeqCst)
                .then(fswatch::ChangeBatch::default))
        }

        fn drain(&mut self) {
            self.pending.store(false, Ordering::SeqCst);
        }

        fn pending(&self) -> bool {
            self.pending.load(Ordering::SeqCst)
        }
    }

    /// `pending()` is True while a change is pending and False once
    /// `try_pop` has returned it, `drain()` has discarded it, or `close()`
    /// has stopped the watch.
    #[test]
    fn nothing_is_pending_once_a_change_is_popped_drained_or_closed() {
        let pending = Arc::new(AtomicBool::new(true));
        let watch = super::Watch {
            inner: std::cell::RefCell::new(Box::new(OneChange {
                pending: pending.clone(),
            })),
            root: std::path::PathBuf::from("/"),
            closed: std::cell::Cell::new(false),
        };
        starlark::environment::Module::with_temp_heap(|module| {
            let value = module.heap().alloc(watch);
            let call = |name: &str| {
                let mut eval = starlark::eval::Evaluator::new(&module);
                let method = value.get_attr_error(name, module.heap()).unwrap();
                eval.eval_function(method, &[], &[]).unwrap()
            };
            let is_pending = || {
                call("pending")
                    .unpack_bool()
                    .expect("pending() returns a bool")
            };
            assert!(is_pending());
            assert!(!call("try_pop").is_none());
            assert!(!is_pending());
            pending.store(true, Ordering::SeqCst);
            assert!(is_pending());
            call("drain");
            assert!(!is_pending());
            pending.store(true, Ordering::SeqCst);
            call("close");
            assert!(!is_pending());
            starlark::Result::Ok(())
        })
        .unwrap();
    }

    /// A write under the root shows up with a root-relative path, and an
    /// ignored prefix never leaks into any batch.
    ///
    /// `ignored.txt` is a file directly under the root, so only the backend's
    /// per-event ignore filter can drop its events. `skip/` is an ignored
    /// directory: inotify never watches it, while macOS's one recursive
    /// FSEvents stream does and the same filter drops its events.
    ///
    /// FSEvents can report changes seconds late when fseventsd is busy, and
    /// replays events from just before the watch started: the tempdir's own
    /// creation arrives as an event on the root itself (path `""`), and can
    /// settle into a batch of its own before any write is reported. So the
    /// task polls until `a.txt` arrives, within a wall-clock deadline, and
    /// checks every batch on the way.
    #[test]
    fn watch_from_starlark_task() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("skip")).unwrap();
        let root_s = root.to_string_lossy();
        let exit = crate::test::eval(&format!(
            r#"
load("@std//time.axl", "monotonic", "sleep_iter")

def _impl(ctx):
    ignore = ["{root}/skip", "{root}/ignored.txt"]
    w = ctx.std.fs.watch("{root}", ignore = ignore, debounce_ms = 50)
    deadline = monotonic() + 60
    for i in sleep_iter(20):
        if monotonic() > deadline:
            fail("a.txt not reported within 60s")
        ctx.std.fs.write("{root}/skip/noise.txt", str(i))
        ctx.std.fs.write("{root}/ignored.txt", str(i))
        ctx.std.fs.write("{root}/a.txt", str(i))
        b = w.try_pop()
        if b == None:
            continue
        if type(b.rescan) != type(True):
            fail("rescan must be a bool")
        paths = [e.path for e in b.events]
        for e in b.events:
            if not (
                isinstance(e, std.fs.watch.CreatedEvent) or
                isinstance(e, std.fs.watch.ModifiedEvent) or
                isinstance(e, std.fs.watch.RemovedEvent)
            ):
                fail("bad event type %s" % type(e))
            # Root-relative, and nothing ignored.
            if e.path not in ["a.txt", ""]:
                fail("unexpected path %r in %s" % (e.path, paths))
        if "a.txt" in paths:
            break
    w.drain()
    return 0

Test = task(implementation = _impl)
"#,
            root = root_s,
        ))
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn watch_rejects_invalid_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let calls = [
            "\"relative/dir\"".to_string(),
            format!("\"{}\", ignore = [\"rel/skip\"]", root.display()),
            format!("\"{}\", debounce_ms = -1", root.display()),
            format!("\"{}\", max_delay_ms = -1", root.display()),
        ];
        for call in calls {
            let result = crate::test::eval(&format!(
                r#"
def _impl(ctx):
    ctx.std.fs.watch({call})
    return 0

Test = task(implementation = _impl)
"#,
            ))
            .run_task(0);
            assert!(result.is_err(), "invalid argument must error: {call}");
        }
    }
}
