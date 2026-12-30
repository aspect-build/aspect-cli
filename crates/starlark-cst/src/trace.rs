//! A test-only record of the printer's and rewriter's decisions, for the formatter
//! corpus tooling that picks a small set of cases covering every decision.
//!
//! With the `trace` feature off (the default), [`event`] is an empty inline function
//! whose closure is never called, so tracing costs nothing. With it on, [`capture`]
//! collects the events of one call on the current thread; outside a capture,
//! events are dropped without being formatted.

/// Records the event `f` describes while a [`capture`] runs on this thread.
#[cfg(not(feature = "trace"))]
#[inline(always)]
pub fn event(_f: impl FnOnce() -> String) {}

/// Runs `f` and returns its result with the events it recorded, in order.
#[cfg(not(feature = "trace"))]
pub fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    (f(), Vec::new())
}

#[cfg(feature = "trace")]
thread_local! {
    static SINK: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Records the event `f` describes while a [`capture`] runs on this thread.
#[cfg(feature = "trace")]
pub fn event(f: impl FnOnce() -> String) {
    SINK.with(|s| {
        if let Some(events) = s.borrow_mut().as_mut() {
            events.push(f());
        }
    });
}

/// Runs `f` and returns its result with the events it recorded, in order.
#[cfg(feature = "trace")]
pub fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let outer = SINK.with(|s| s.borrow_mut().replace(Vec::new()));
    let out = f();
    let events = SINK.with(|s| std::mem::replace(&mut *s.borrow_mut(), outer));
    (out, events.unwrap_or_default())
}

/// Whether a [`capture`] runs on this thread: callers skip work that only feeds
/// [`event`].
#[cfg(not(feature = "trace"))]
#[inline(always)]
pub fn active() -> bool {
    false
}

/// Whether a [`capture`] runs on this thread: callers skip work that only feeds
/// [`event`].
#[cfg(feature = "trace")]
pub fn active() -> bool {
    SINK.with(|s| s.borrow().is_some())
}
