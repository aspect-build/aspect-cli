//! Opt-in timings of a run, for profiling: how long each stage of the
//! pipeline took, and how much time AXL callbacks spent, per hook and
//! language.
//!
//! Off unless the `ASPECT_GENERATE_TIMINGS` environment variable is set and not empty,
//! read once per process. When off, [`stage`] and [`callback`] return a
//! guard that records nothing, at the cost of one load of a cached flag.
//!
//! The totals are process-wide and never reset: they are meant for a
//! process that runs one run, as `aspect generate` does, whose caller prints
//! [`report`] when it ends. A stage is timed on the driver's thread, wall
//! clock, summed over the calls the driver makes (`configure` and `index`
//! run twice in the default driver); a stage timed inside another, such as
//! `extract.save` inside `extract`, counts in both. A callback is timed on
//! the worker thread that runs it, so callback totals add up time across
//! threads and can exceed the stage that ran them; they include the Rust
//! work the callback asks the core for through its ctx. Handing a
//! language's `ctx.data` to a callback or finder, and building the layer a
//! `configure` call leaves ([`crate::data`]), is also totalled per
//! language, as part of the callbacks' time.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::language::Hook;

/// The environment variable that turns timings on.
pub const ENV: &str = "ASPECT_GENERATE_TIMINGS";

#[derive(Default)]
struct Totals {
    /// Stage name to (total, calls), in the order stages first ran.
    stages: Vec<(&'static str, Duration, u64)>,
    /// (hook, language) to (total, calls).
    callbacks: BTreeMap<(Hook, String), (Duration, u64)>,
    /// Language to (total, calls) of handling its `ctx.data`.
    data: BTreeMap<String, (Duration, u64)>,
    /// Free-form lines a stage adds, such as cache counts.
    notes: Vec<String>,
}

fn totals() -> &'static Mutex<Totals> {
    static TOTALS: OnceLock<Mutex<Totals>> = OnceLock::new();
    TOTALS.get_or_init(Default::default)
}

/// Whether timings are on.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os(ENV).is_some_and(|v| !v.is_empty()))
}

enum Slot {
    Stage(&'static str),
    Callback(Hook, String),
    Data(String),
}

/// Records the time from its creation to its drop, when timings are on.
pub struct Guard(Option<(Instant, Slot)>);

impl Totals {
    fn add(&mut self, slot: Slot, elapsed: Duration) {
        match slot {
            Slot::Stage(name) => match self.stages.iter_mut().find(|(n, ..)| *n == name) {
                Some((_, total, calls)) => {
                    *total += elapsed;
                    *calls += 1;
                }
                None => self.stages.push((name, elapsed, 1)),
            },
            Slot::Callback(hook, lang) => {
                let e = self.callbacks.entry((hook, lang)).or_default();
                e.0 += elapsed;
                e.1 += 1;
            }
            Slot::Data(lang) => {
                let e = self.data.entry(lang).or_default();
                e.0 += elapsed;
                e.1 += 1;
            }
        }
    }

    fn render(&self) -> String {
        let ms = |d: &Duration| d.as_secs_f64() * 1000.0;
        let mut out = String::from("generate timings (ms):\n");
        for (name, total, calls) in &self.stages {
            out.push_str(&format!(
                "  stage    {name:<24} {:>10.1}  x{calls}\n",
                ms(total)
            ));
        }
        for ((hook, lang), (total, calls)) in &self.callbacks {
            let name = format!("{lang}.{hook}");
            out.push_str(&format!(
                "  callback {name:<24} {:>10.1}  x{calls}\n",
                ms(total)
            ));
        }
        for (lang, (total, calls)) in &self.data {
            let name = format!("{lang}.ctx.data");
            out.push_str(&format!(
                "  data     {name:<24} {:>10.1}  x{calls}\n",
                ms(total)
            ));
        }
        for line in &self.notes {
            out.push_str(&format!("  {line}\n"));
        }
        out
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((start, slot)) = self.0.take() {
            let elapsed = start.elapsed();
            totals().lock().unwrap().add(slot, elapsed);
        }
    }
}

/// Times a stage of the run until the guard drops.
pub fn stage(name: &'static str) -> Guard {
    Guard(enabled().then(|| (Instant::now(), Slot::Stage(name))))
}

/// Times one call of `language`'s `hook` until the guard drops.
pub fn callback(hook: Hook, language: &str) -> Guard {
    Guard(enabled().then(|| (Instant::now(), Slot::Callback(hook, language.to_owned()))))
}

/// Times one handling of `language`'s `ctx.data` until the guard drops.
pub fn data(language: &str) -> Guard {
    Guard(enabled().then(|| (Instant::now(), Slot::Data(language.to_owned()))))
}

/// Adds a line to the report, when timings are on.
pub fn note(line: impl FnOnce() -> String) {
    if enabled() {
        totals().lock().unwrap().notes.push(line());
    }
}

/// The totals as a report, one line per stage, callback and note, or None
/// when timings are off.
pub fn report() -> Option<String> {
    enabled().then(|| totals().lock().unwrap().render())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_add_up_by_slot_and_render() {
        let mut t = Totals::default();
        t.add(Slot::Stage("walk"), Duration::from_millis(2));
        t.add(Slot::Stage("extract"), Duration::from_millis(5));
        t.add(Slot::Stage("walk"), Duration::from_millis(1));
        t.add(
            Slot::Callback(Hook::GenerateRules, "go".into()),
            Duration::from_millis(4),
        );
        t.add(Slot::Data("go".into()), Duration::from_millis(1));
        t.notes.push("extraction cache: 1 hit".into());
        assert_eq!(
            t.render(),
            "generate timings (ms):\n\
             \x20 stage    walk                            3.0  x2\n\
             \x20 stage    extract                         5.0  x1\n\
             \x20 callback go.generate_rules               4.0  x1\n\
             \x20 data     go.ctx.data                     1.0  x1\n\
             \x20 extraction cache: 1 hit\n"
        );
    }
}
