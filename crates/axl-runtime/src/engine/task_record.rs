//! `task.json`: a task invocation's own record in its history entry (see
//! [`super::history`]), what a history list, a re-run or a browser reads
//! without opening a build's files.
//!
//! It is written when the task starts (`status: running`, with this
//! process's pid, so a run that crashed is told by a pid no longer alive),
//! again as each Bazel invocation ends, and once more when the task ends
//! (for a run the TUI shows that handed over to a program, as it hands over
//! and again when the program ends), each time whole, through a temp file
//! renamed over it, so a reader never sees half of one. Like everything in
//! the entry it is readable by its user alone (`0600`). A task that runs
//! Bazel again and again (`--watch`) keeps only its newest Bazel
//! invocations: one whose folder it removes leaves the record as it goes,
//! counted in what was dropped ([`DroppedBuilds`]), so the record stays as
//! small over hours as over minutes.
//!
//! The command line is kept as it was typed (`argv`), since running it again
//! needs it whole; whatever shows it (`ctx.std.history`, `aspect history`)
//! redacts it first ([`redact_argv`]): the rules every shown command line
//! gets (`bazel::bes::redact::redact_shown_args`: headers, env-passthrough
//! values, URL credentials, settings named like a secret), and each flag the
//! task or a feature declared secret (`args.string(secret = True)`), whose
//! spellings are kept beside it (`secret_flags`), with the values those were
//! given scrubbed from the rest of the command line, the error and the line
//! the task ended on. A Bazel invocation's flags are kept redacted by the
//! same rules, an rc entry (`--default_override=N:section=<flag>`) as its
//! flag typed. Once a prune removes the entry's other files
//! ([`TaskRecord::evict`]), the command line is redacted in place, so a
//! secret outlives the run's files by no more than they did; a run that
//! kept no files keeps it as typed until its record goes, after 90 days at
//! most (see `Retention::record_age`).
//!
//! Schema version [`SCHEMA`]; a reader skips a record with a newer one.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use bazel::bes::sink::summary::Summary;
use serde::{Deserialize, Serialize};

use crate::engine::generated_vars::{GENERATED_VARS, generated_var};

/// The record's file name in an entry.
pub const FILE_NAME: &str = "task.json";

/// The schema this writes.
pub const SCHEMA: u32 = 1;

/// How long the task's end waits for the commit and branch read at its
/// start; whether the tree was dirty is taken only if it has come by then,
/// since `git status` can take seconds in a large repository.
const GIT_WAIT: Duration = Duration::from_millis(100);

/// How much of a run's `output.ansi` is counted ([`TaskRecord::output_count`]):
/// its first `bytes` hold `line_ends` newlines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputCount {
    pub bytes: u64,
    pub line_ends: u64,
}

/// A task invocation's record.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub schema: u32,
    /// `running`, then `ended`.
    pub status: String,
    pub cli_version: String,
    pub task: TaskIdentity,
    /// The process that ran it: one no longer alive with `status: running`
    /// ended without writing its end.
    pub pid: u32,
    /// The command line as typed, the program first; redacted once
    /// `argv_redacted`.
    pub argv: Vec<String>,
    #[serde(default)]
    pub argv_redacted: bool,
    /// The flag spellings whose values are secrets (`--token`, `-t`,
    /// `--feature:token`).
    #[serde(default)]
    pub secret_flags: Vec<String>,
    /// The short flags that take a value but are not secrets (`-m`), to tell
    /// a cluster's value from a secret flag in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub value_shorts: Vec<String>,
    /// For a run the TUI typed with variables (`$TOKEN`), its words as typed,
    /// as long as `argv` (the program first): a word that names a variable
    /// as written, every other word as `argv` has it; each `$` and
    /// backslash not part of a variable escaped ([`typed_form`]). The TUI
    /// shows and recalls a run by them; nothing else reads them. Redacted
    /// with `argv` ([`TaskRecord::redacted`]): each word that names no
    /// variable as `argv`'s redacted word.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub typed_argv: Vec<String>,
    /// The values the TUI's variables gave `argv`'s words ([`TypedLine`]),
    /// but for the generated ones' ([`GENERATED_VARS`]): secrets of this
    /// run whatever their flags, redacted wherever its secret flags' values
    /// are. Never written: `argv` keeps each word that
    /// holds one redacted ([`recorded_argv`]), and a run again expands its
    /// variables anew ([`expand_typed`]).
    #[serde(skip)]
    pub values: Vec<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<Git>,
    /// RFC 3339, UTC, in milliseconds.
    pub started: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The task's exit code; absent while it runs and for a task that
    /// failed with an error (`error`). For one that handed over
    /// (`handed_over`), the program's, once a run the TUI shows saw it end
    /// (or the stop that ended it: 128 + its signal); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u8>,
    /// Whether the task became another command (`Command.exec()`). Its
    /// exit code is that command's own, known only where the run waits on
    /// it (a run the TUI shows), which then writes it, the time it ended and
    /// whether the run was stopped (`cancelled`) once it ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handed_over: bool,
    /// How the TUI showed the run, written for every run it shows: for a
    /// bridged child, `"view"` once it had its run view, as it
    /// started a build (`{"t": "build"}` on the bridge) or its task asks
    /// for one from its start (`task(display = "view")`, `{"t":
    /// "view"}`), else its task's `display=` (`"pane"`); `"terminal"`
    /// for a run the TUI gave the terminal to (`task(display =
    /// "terminal")`, marked by `ASPECT_TUI_DISPLAY`). Absent only for a
    /// run the TUI did not show ([`crate::engine::bridge::display`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display: String,
    /// Whether the task's console printed its closing line, written once
    /// the run ended for a run the TUI shows as a bridged child: false for
    /// one that ended without it (stopped by force, or failed with an
    /// error), whose output then does not say how it ended
    /// ([`crate::engine::bridge::closing_line_printed`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing_line_printed: Option<bool>,
    /// What the task's `output.ansi` held as its end was written, so a
    /// reader counts its lines from there on rather than from its start
    /// (`ctx.std.history.read_output`); what is printed after the task's
    /// end (its closing line) is appended past it. Absent while the task
    /// runs, and for a file its process did not write whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_count: Option<OutputCount>,
    /// The line the task ended on (`Successful build`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conclusion: String,
    /// The error a task that failed outright ended with.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Whether the run was cancelled (Ctrl+C, a signal, or AXL) by the time
    /// its last terminal status update went out, or its body ended if none
    /// did or a status surface was still open (`TaskInfo::cancelled_reading`),
    /// whatever its exit code; a later cancel does not count. This is the raw
    /// reading: `std::history`'s `outcome` reads a run as cancelled only when
    /// it also exited non-zero.
    #[serde(default)]
    pub cancelled: bool,
    /// For a run a stop (Ctrl+C, SIGTERM, a hangup) ended before its task
    /// began, the CLI's start-up stage the stop came in: `load` (reading the
    /// AXL files and discovering the tasks), `configs` (running the
    /// `config.axl` files) or `features` (from then until the task began:
    /// reading the command line and running the features). Its task never
    /// ran: no hook, no body. Absent for every other run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_in: Option<String>,
    /// Results pages and the like (`ctx.std.history.link`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// Each Bazel invocation kept, in order (see [`dropped`](Self::dropped)).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bazel: Vec<BazelRecord>,
    /// The Bazel invocations dropped from [`bazel`](Self::bazel), the task
    /// keeping only its newest ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<DroppedBuilds>,
    /// When a prune removed the entry's other files, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evicted: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskIdentity {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Git {
    pub commit: String,
    /// The branch checked out (`main`); absent when `HEAD` is detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Whether tracked files differed from the commit; absent when that had
    /// not been told by the task's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub label: String,
    pub url: String,
}

/// One Bazel invocation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BazelRecord {
    /// Its place among the task's Bazel invocations, from 1: the `n` of
    /// `Bazel <n>` wherever one is shown, counting those dropped, so it is
    /// not its index in the record.
    #[serde(default)]
    pub number: u32,
    /// The Bazel command (`build`, `test`).
    pub command: String,
    pub patterns: Vec<String>,
    /// Its flags, redacted (`History::bazel_started`).
    pub flags: Vec<String>,
    /// Its folder in the entry (`bazel/1`), when it kept files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub started: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why its client never got going (a stream that could not be bound).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// The id every gRPC BES sink indexed it under: its first attempt's,
    /// when bazel retried the build within the invocation.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sink_invocation_id: String,
    /// What its build event stream said, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Summary>,
    /// What its trace profile said, once the task read it
    /// (`build.profile()`), the run's secret values scrubbed from it, kept
    /// small (`compact_profile`). It outlives the profile itself, so builds
    /// can be compared after their files are pruned.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "compact_profile"
    )]
    pub profile: Option<bazel::profile::summary::Summary>,
    /// The pid of the Bazel server it ran on, as read before it started (a
    /// hint: a server replaced in between leaves the old one's), which says
    /// which later builds' starts bound its upload (see
    /// `history::trim_builds`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_pid: Option<u32>,
}

/// The most target patterns [`DroppedBuilds::patterns`] keeps.
const DROPPED_PATTERNS: usize = 20;

/// The Bazel invocations a task dropped from its record, keeping only its
/// newest ones (see `history::trim_builds`), as one: enough for the run's
/// counts and the line that stands for them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DroppedBuilds {
    /// How many.
    pub builds: u32,
    /// The lowest of their [`numbers`](BazelRecord::number).
    pub first: u32,
    /// The highest of their numbers.
    pub last: u32,
    /// When the first of them started, RFC 3339.
    pub started: String,
    /// How many ended other than with exit code 0: non-zero, by a signal,
    /// or never got going.
    pub failed: u32,
    /// Their summaries' targets built, added up.
    pub targets_built: u64,
    /// Their summaries' targets failed, added up.
    pub targets_failed: u64,
    /// Their summaries' tests passed, added up.
    pub tests_passed: u64,
    /// Their summaries' tests failed, added up.
    pub tests_failed: u64,
    /// Their summaries' targets skipped, added up.
    #[serde(default)]
    pub targets_skipped: u64,
    /// Their summaries' targets that failed themselves
    /// ([`Summary::targets_failed_own`], else `targets_failed` for one that
    /// has none), added up: what a run's failure count takes of them, by
    /// their sums, as their labels are gone. None, as in a [`Summary`], for
    /// none summed (an older record's), which a reader then counts by
    /// `targets_failed` (`history_query.failure_pair`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets_failed_own: Option<u64>,
    /// Their summaries' failed target pattern entries
    /// ([`Summary::target_pattern_failures`], 0 for one that has none),
    /// added up, as `targets_failed_own`; None for none summed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_pattern_failures: Option<u64>,
    /// Their summaries' targets blocked by others' failures, added up; None
    /// as `targets_failed_own`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets_blocked: Option<u64>,
    /// Their summaries' tests that failed to build, added up (each counted
    /// in `tests_failed` and as a target too); None as `targets_failed_own`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_failed_to_build: Option<u64>,
    /// The target patterns they ran, each once, the first
    /// [`DROPPED_PATTERNS`] of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    /// Their folders (`bazel/<n>`, by `n`) not yet seen gone: dropped first,
    /// then removed, so one the process left behind is still known. The
    /// history's own bookkeeping: not handed out to readers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removing: Vec<u32>,
}

impl DroppedBuilds {
    /// Count `b` in, its folder numbered `folder` among those removing.
    fn add(&mut self, b: &BazelRecord, folder: Option<u32>) {
        if self.builds == 0 || b.number < self.first {
            self.first = b.number;
            self.started = b.started.clone();
        }
        self.last = self.last.max(b.number);
        self.builds += 1;
        let failed = match b.exit_code {
            Some(code) => code != 0,
            None => b.ended.is_some() || !b.error.is_empty(),
        };
        if failed {
            self.failed += 1;
        }
        if let Some(s) = &b.summary {
            self.add_summary(s);
        }
        for p in &b.patterns {
            if self.patterns.len() < DROPPED_PATTERNS && !self.patterns.contains(p) {
                self.patterns.push(p.clone());
            }
        }
        if let Some(n) = folder
            && !self.removing.contains(&n)
        {
            self.removing.push(n);
        }
    }

    /// Add the counts of `s`, a dropped build's summary, in.
    fn add_summary(&mut self, s: &Summary) {
        self.targets_built += s.targets_built;
        self.targets_failed += s.targets_failed;
        self.tests_passed += s.tests_passed;
        self.tests_failed += s.tests_failed;
        self.targets_skipped += s.targets_skipped;
        let add = |sum: &mut Option<u64>, n: u64| *sum = Some(sum.unwrap_or_default() + n);
        add(
            &mut self.targets_failed_own,
            s.targets_failed_own.unwrap_or(s.targets_failed),
        );
        add(
            &mut self.target_pattern_failures,
            s.target_pattern_failures.unwrap_or_default(),
        );
        add(
            &mut self.targets_blocked,
            s.targets_blocked.unwrap_or_default(),
        );
        add(
            &mut self.tests_failed_to_build,
            s.tests_failed_to_build.unwrap_or_default(),
        );
    }

    /// Whether the build numbered `number`, not in the record, is among
    /// these.
    fn holds(&self, number: u32) -> bool {
        self.first <= number && number <= self.last
    }
}

impl BazelRecord {
    /// Drop its failures' logs' paths, whose files are gone.
    fn drop_logs(&mut self) {
        if let Some(s) = self.summary.as_mut() {
            for f in &mut s.failures {
                f.logs.clear();
            }
        }
    }
}

impl TaskRecord {
    /// How many Bazel invocations the task ran, those dropped included: the
    /// number of the last one.
    pub fn builds_run(&self) -> u32 {
        self.dropped.as_ref().map_or(0, |d| d.builds) + self.bazel.len() as u32
    }

    /// Drop the Bazel invocation numbered `number` from the record into
    /// [`dropped`](Self::dropped), its folder, numbered `folder`, among
    /// those to remove. Whether it was there.
    pub fn drop_build(&mut self, number: u32, folder: Option<u32>) -> bool {
        let Some(i) = self.bazel.iter().position(|b| b.number == number) else {
            return false;
        };
        let b = self.bazel.remove(i);
        self.dropped.get_or_insert_default().add(&b, folder);
        true
    }

    /// Forget the run's files: the command line redacted (as
    /// [`redacted`](Self::redacted) shows it), the logs' paths dropped, no
    /// dropped build's folder left being removed, the time noted.
    pub fn evict(&mut self, at: SystemTime) {
        self.redact();
        for b in &mut self.bazel {
            b.drop_logs();
        }
        if let Some(d) = self.dropped.as_mut() {
            d.removing.clear();
        }
        self.evicted = Some(timestamp(at));
    }

    /// The record as shown: its command line redacted, and its secrets'
    /// values scrubbed from the error and the line it ended on.
    pub fn redacted(&self) -> TaskRecord {
        let mut shown = self.clone();
        shown.redact();
        shown
    }

    fn redact(&mut self) {
        if self.argv_redacted {
            return;
        }
        let values = self.secret_values();
        let argv = scrub(
            &redact_argv(&self.argv, &self.secret_flags, &self.value_shorts),
            &self.values,
        );
        self.typed_argv = redact_typed(&self.typed_argv, &argv);
        self.argv = argv;
        let text = scrub(&[self.error.clone(), self.conclusion.clone()], &values);
        (self.error, self.conclusion) = (text[0].clone(), text[1].clone());
        self.values.clear();
        self.argv_redacted = true;
    }

    /// The run's secret values: its secret flags' (`secret_values`) and
    /// what the TUI's variables gave it (`values`).
    pub fn secret_values(&self) -> Vec<String> {
        let mut values = secret_values(&self.argv, &self.secret_flags, &self.value_shorts);
        values.extend(self.values.iter().cloned());
        values
    }
}

/// What a record keeps of a profile summary's lists, the longest first:
/// what the surfaces that read a record show.
const KEPT_STEPS: usize = 15;
const KEPT_SLOWEST: usize = 10;
const KEPT_MNEMONICS: usize = 10;
const KEPT_FETCHES: usize = 5;
/// The most characters of an action's description a record keeps: enough
/// to name the file it works on (`Compiling foo/a.cc`).
const KEPT_DESCRIPTION: usize = 120;

/// A profile summary as a record keeps it, small however large the build:
/// the critical path's [`KEPT_STEPS`] longest steps in their order (the
/// rest counted in `steps_omitted`), the [`KEPT_SLOWEST`] slowest actions,
/// the [`KEPT_MNEMONICS`] mnemonics that took longest and the
/// [`KEPT_FETCHES`] slowest repository fetches; an action's `description`
/// cut to [`KEPT_DESCRIPTION`] characters; and none of what the summary,
/// being `#[serde(default)]`, reads back as its default: `null`, an empty
/// list or object, a breakdown's zero fields, `critical: false`. A step's
/// breakdown that was all zero so reads back as none.
fn compact_profile<S: serde::Serializer>(
    profile: &Option<bazel::profile::summary::Summary>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde_json::Value;
    fn prune(v: &mut Value, in_breakdown: bool) {
        match v {
            Value::Array(items) => items.iter_mut().for_each(|v| prune(v, false)),
            Value::Object(map) => {
                if let Some(Value::String(d)) = map.get_mut("description")
                    && d.chars().count() > KEPT_DESCRIPTION
                {
                    *d = d.chars().take(KEPT_DESCRIPTION - 1).chain(['…']).collect();
                }
                map.iter_mut()
                    .for_each(|(key, v)| prune(v, key == "breakdown"));
                map.retain(|key, v| match v {
                    Value::Null => false,
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => !o.is_empty(),
                    Value::Number(n) if in_breakdown => n.as_f64() != Some(0.0),
                    Value::Bool(false) => key != "critical",
                    _ => true,
                });
            }
            _ => {}
        }
    }
    let Some(profile) = profile else {
        return serializer.serialize_none();
    };
    let mut profile = profile.clone();
    if let Some(cp) = &mut profile.critical_path
        && cp.steps.len() > KEPT_STEPS
    {
        let mut longest: Vec<usize> = (0..cp.steps.len()).collect();
        longest.sort_by_key(|&i| (std::cmp::Reverse(cp.steps[i].ms), i));
        longest.truncate(KEPT_STEPS);
        longest.sort_unstable();
        cp.steps_omitted += (cp.steps.len() - KEPT_STEPS) as u64;
        cp.steps = longest.into_iter().map(|i| cp.steps[i].clone()).collect();
    }
    profile.slowest.truncate(KEPT_SLOWEST);
    profile.mnemonics.truncate(KEPT_MNEMONICS);
    if let Some(r) = &mut profile.repositories {
        r.slowest.truncate(KEPT_FETCHES);
    }
    let mut json = serde_json::to_value(&profile).map_err(serde::ser::Error::custom)?;
    prune(&mut json, false);
    serde::Serialize::serialize(&json, serializer)
}

/// The shortest secret value scrubbed wherever it appears ([`scrub`]):
/// shorter ones would match too much text that is not them.
const MIN_SCRUBBED: usize = 4;

/// Whether `value`, a secret, is scrubbed wherever it appears: by [`scrub`]
/// in the record and in the task's output files (`crate::out`).
pub fn scrubs(value: &str) -> bool {
    value.chars().count() >= MIN_SCRUBBED
}

/// `argv` with secrets redacted: the value of each of `secret_flags`, as
/// `--flag=value`, `--flag value`, `-f value`, `-fvalue`, or in a cluster of
/// short flags (`-vf value`, `-vfvalue`); only `--flag=value` and `-f=value`
/// for one spelled with a trailing `=`, a flag that may be given bare; each
/// such value anywhere else in it
/// too ([`scrub`]), as when a task passes it on in another flag; then
/// everything by the rules every shown command line gets
/// (`bazel::bes::redact::redact_shown_args`). After a bare `--` only the
/// scrub and those rules apply.
pub fn redact_argv(
    argv: &[String],
    secret_flags: &[String],
    value_shorts: &[String],
) -> Vec<String> {
    let (out, values) = split_secrets(argv, secret_flags, value_shorts);
    let out = scrub(&out, &values);
    bazel::bes::redact::redact_shown_args(out.iter().map(String::as_str), &[])
}

/// `typed` (a run's words as the TUI typed them, as long as `redacted`)
/// as shown: a word that names a variable as typed, which holds no value,
/// every other word as `redacted` (the run's `argv` redacted) has it, in
/// typed form ([`typed_form`]), so a secret typed in it is redacted as
/// there. Empty where the two differ in length.
pub fn redact_typed(typed: &[String], redacted: &[String]) -> Vec<String> {
    if typed.len() != redacted.len() {
        return vec![];
    }
    typed
        .iter()
        .zip(redacted)
        .map(|(t, r)| {
            if names_variable(t) {
                t.clone()
            } else {
                typed_form(r)
            }
        })
        .collect()
}

/// A word as the TUI keeps it typed, in parts: `Ok(c)` a character (its
/// escape read: `\$` a `$`, `\\` a backslash), `Err(name)` a variable
/// (`$NAME`, `${NAME}`).
fn typed_parts(word: &str) -> Vec<Result<char, String>> {
    let chars: Vec<char> = word.chars().collect();
    let mut parts = vec![];
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            parts.push(Ok(chars[i + 1]));
            i += 2;
            continue;
        }
        if c == '$' {
            let braced = chars.get(i + 1) == Some(&'{');
            let at = (i + if braced { 2 } else { 1 }).min(chars.len());
            let n = chars[at..]
                .iter()
                .enumerate()
                .take_while(|(k, c)| {
                    **c == '_' || c.is_ascii_alphabetic() || (*k > 0 && c.is_ascii_digit())
                })
                .count();
            if n > 0 && (!braced || chars.get(at + n) == Some(&'}')) {
                parts.push(Err(chars[at..at + n].iter().collect()));
                i = at + n + usize::from(braced);
                continue;
            }
        }
        parts.push(Ok(c));
        i += 1;
    }
    parts
}

/// Whether `word`, as the TUI keeps a typed word (`typed_argv`), names a
/// variable (`$TOKEN`, `${TOKEN}`).
pub fn names_variable(word: &str) -> bool {
    typed_parts(word).iter().any(Result::is_err)
}

/// `word`, as the TUI keeps a typed word, with each variable's value and
/// its escapes read, as the TUI's prompt runs it, and the values the
/// variables gave it, its secrets: a generated variable's from
/// [`generated_var`], no secret, any other's from `var`; an error that
/// names a variable `var` has no value for.
pub fn expand_typed(
    word: &str,
    var: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<(String, Vec<String>)> {
    let mut out = String::with_capacity(word.len());
    let mut values = vec![];
    for part in typed_parts(word) {
        match part {
            Ok(c) => out.push(c),
            Err(name) => {
                if let Some(value) = generated_var(&name) {
                    out.push_str(&value);
                } else if let Some(value) = var(&name) {
                    out.push_str(&value);
                    values.push(value);
                } else {
                    anyhow::bail!("{name} is unset");
                }
            }
        }
    }
    Ok((out, values))
}

/// The variable a run's [`TypedLine`] is told in, as JSON
/// (`{"words": [...], "values": [...]}`): by the TUI, for a run it typed
/// with variables, and by `ctx.std.history.command`, for a run of one
/// again.
pub const TYPED_VAR: &str = "ASPECT_TUI_TYPED";

/// How a run was typed with variables (`$TOKEN`): its words as typed, the
/// program first (`words`, each in [`typed_form`] but for its variables),
/// and the values the variables gave them (`values`), secrets of the run,
/// none of them a generated variable's ([`GENERATED_VARS`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TypedLine {
    pub words: Vec<String>,
    pub values: Vec<String>,
}

impl TypedLine {
    /// Read from [`TYPED_VAR`]'s JSON; None for anything else.
    pub fn parse(text: &str) -> Option<TypedLine> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        value.as_object()?;
        let list = |key: &str| -> Option<Vec<String>> {
            match value.get(key) {
                None => Some(vec![]),
                Some(v) => serde_json::from_value(v.clone()).ok(),
            }
        };
        Some(TypedLine {
            words: list("words")?,
            values: list("values")?,
        })
    }

    /// As [`TYPED_VAR`] carries it.
    pub fn to_json(&self) -> String {
        serde_json::json!({"words": self.words, "values": self.values}).to_string()
    }

    /// What a run with `argv` records of it: the values, and the typed
    /// words where they match it word for word after the program (as long,
    /// each word the same in typed form or one that names a variable), the
    /// program as `argv` has it; else none. A line that names more words
    /// variables than were only redacts more of them.
    pub fn for_run(&self, argv: &[String]) -> TypedLine {
        let matches = !argv.is_empty()
            && self.words.len() == argv.len()
            && self.words[1..]
                .iter()
                .zip(&argv[1..])
                .all(|(t, a)| *t == typed_form(a) || names_variable(t));
        let words = if matches {
            std::iter::once(typed_form(&argv[0]))
                .chain(self.words[1..].iter().cloned())
                .collect()
        } else {
            vec![]
        };
        TypedLine {
            words,
            values: self.values.clone(),
        }
    }
}

/// `argv` as a record keeps a run the TUI typed with variables, and
/// whether it is redacted whole (`argv_redacted`): each word that
/// `typed.words` (as long) says names a variable with its variables
/// redacted (`--token=<REDACTED>`), so no value they gave is kept, the
/// others as they are, as is one whose variables are all generated
/// ([`GENERATED_VARS`]), whose values are no secret; a word that mixes a
/// secret and a generated one has each of its variables redacted, the
/// generated one's value too. Where the words
/// cannot be matched (none typed), every word that holds a value, however
/// short, redacted whole, the command line then not one to run again.
pub fn recorded_argv(argv: &[String], typed: &TypedLine) -> (Vec<String>, bool) {
    let values: Vec<&String> = typed.values.iter().filter(|v| !v.is_empty()).collect();
    if values.is_empty() {
        return (argv.to_vec(), false);
    }
    let redacted = bazel::bes::redact::REDACTED;
    if typed.words.len() != argv.len() {
        let words = argv
            .iter()
            .enumerate()
            .map(|(i, a)| {
                if i > 0 && values.iter().any(|v| a.contains(v.as_str())) {
                    redacted.to_owned()
                } else {
                    a.clone()
                }
            })
            .collect();
        return (words, true);
    }
    let words = argv
        .iter()
        .zip(&typed.words)
        .map(|(a, t)| {
            let parts = typed_parts(t);
            let generated = |p: &Result<char, String>| match p {
                Ok(_) => true,
                Err(name) => GENERATED_VARS.contains(&name.as_str()),
            };
            if parts.iter().all(generated) {
                return a.clone();
            }
            parts
                .into_iter()
                .map(|p| p.map(String::from).unwrap_or_else(|_| redacted.to_owned()))
                .collect()
        })
        .collect();
    (words, false)
}

/// `word` as the TUI keeps a typed word that names no variable: each `$`
/// and backslash escaped (`\$`, `\\`), so neither reads as a variable or
/// an escape.
pub fn typed_form(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        if c == '$' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The values `argv` gives the flags in `secret_flags`, in every spelling
/// [`redact_argv`] takes.
pub fn secret_values(
    argv: &[String],
    secret_flags: &[String],
    value_shorts: &[String],
) -> Vec<String> {
    split_secrets(argv, secret_flags, value_shorts).1
}

/// Each of `args` with every one of `values` (those of at least
/// [`MIN_SCRUBBED`] characters) in it replaced by the redaction marker.
pub fn scrub(args: &[String], values: &[String]) -> Vec<String> {
    let redacted = bazel::bes::redact::REDACTED;
    let mut values: Vec<&String> = values.iter().filter(|v| scrubs(v)).collect();
    // Longest first, so a value inside another is not replaced first.
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    args.iter()
        .map(|arg| {
            let mut arg = arg.clone();
            for v in &values {
                if arg.contains(v.as_str()) {
                    arg = arg.replace(v.as_str(), redacted);
                }
            }
            arg
        })
        .collect()
}

/// `argv` with the values of `secret_flags` replaced, and those values. A
/// spelling ending in `=` (a flag that may be given bare) takes its value
/// only after `=`, never from the next argument. `value_shorts` are the
/// other short flags that take a value (`-m`, or `-m=` for one that may be
/// bare): in a cluster, one takes the rest of it, as the parser reads it
/// (one that may be bare only after `=`), so no secret flag follows it there.
fn split_secrets(
    argv: &[String],
    secret_flags: &[String],
    value_shorts: &[String],
) -> (Vec<String>, Vec<String>) {
    let redacted = bazel::bes::redact::REDACTED;
    let spelled = |f: &String| (f.trim_end_matches('=').to_owned(), !f.ends_with('='));
    let long: Vec<(String, bool)> = secret_flags
        .iter()
        .filter(|f| f.starts_with("--"))
        .map(spelled)
        .collect();
    let short: Vec<(char, bool)> = secret_flags
        .iter()
        .filter(|f| !f.starts_with("--"))
        .filter_map(|f| {
            let (flag, next) = spelled(f);
            let mut c = flag.strip_prefix('-')?.chars();
            let only = c.next()?;
            c.next().is_none().then_some((only, next))
        })
        .collect();
    let mut out = Vec::with_capacity(argv.len());
    let mut values = vec![];
    let mut takes_value = false;
    let mut ended = false;
    for arg in argv {
        if takes_value {
            takes_value = false;
            values.push(arg.clone());
            out.push(redacted.to_string());
            continue;
        }
        if ended || arg == "--" {
            ended = true;
            out.push(arg.clone());
            continue;
        }
        if let Some((_, next)) = long.iter().find(|(f, _)| arg == f) {
            takes_value = *next;
            out.push(arg.clone());
            continue;
        }
        let with_eq = long.iter().find_map(|(f, _)| {
            arg.strip_prefix(f.as_str())
                .and_then(|r| r.strip_prefix('='))
                .map(|v| (f, v))
        });
        if let Some((flag, value)) = with_eq {
            values.push(value.to_owned());
            out.push(format!("{flag}={redacted}"));
            continue;
        }
        // A cluster of short flags (letters and digits up to the secret one,
        // so a negative pattern like `-//pkg/test:all` is none): the first
        // secret one takes the rest of the token as its value (an `=` before
        // it dropped), or, at the end, the next token.
        let cluster = arg
            .strip_prefix('-')
            .filter(|c| !c.is_empty() && !c.starts_with('-'));
        let found = cluster.and_then(|cluster| {
            cluster
                .char_indices()
                .take_while(|(_, c)| c.is_ascii_alphanumeric())
                // Up to and including the first that takes a value: the rest
                // is its value.
                // (one that may be bare, spelled `-m=`, only when `=`
                // follows it: else it is bare, and the next letter a flag).
                .scan(false, |past_value, (at, c)| {
                    if *past_value {
                        return None;
                    }
                    let after = &cluster[at + c.len_utf8()..];
                    let mut buf = [0; 4];
                    let letter = c.encode_utf8(&mut buf);
                    *past_value = value_shorts.iter().any(|v| match v.strip_prefix('-') {
                        Some(v) if v == letter => true,
                        Some(v) => v.strip_suffix('=') == Some(letter) && after.starts_with('='),
                        None => false,
                    });
                    Some((at, c))
                })
                // The first secret one that takes a value here: one that may
                // be bare takes none without `=`, and the letters after it
                // are other flags, a secret one among them maybe.
                .find_map(|(at, c)| {
                    let after = &cluster[at + c.len_utf8()..];
                    short
                        .iter()
                        .find(|(s, next)| *s == c && (*next || after.starts_with('=')))
                        .map(|(_, next)| (cluster, at, c, *next))
                })
        });
        if let Some((cluster, at, c, next)) = found {
            let head = &arg[..1 + at + c.len_utf8()];
            let rest = &cluster[at + c.len_utf8()..];
            if rest.is_empty() {
                takes_value = next;
                out.push(arg.clone());
            } else {
                let (eq, value) = match rest.strip_prefix('=') {
                    Some(v) => ("=", v),
                    None => ("", rest),
                };
                values.push(value.to_owned());
                out.push(format!("{head}{eq}{redacted}"));
            }
            continue;
        }
        out.push(arg.clone());
    }
    (out, values)
}

/// Whether a process `pid` is alive on this machine (one this user may not
/// signal counts).
pub fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // Signal 0 checks for the process without sending anything.
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
            Ok(()) | Err(nix::errno::Errno::EPERM) => true,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// How long a record may say `running` without being written before its
/// run is taken to have ended without saying so, though a process has its
/// pid: pids are reused, and a crash's would keep its files forever.
pub(crate) const RUNNING_IDLE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Whether the run of `record`, last written at `written`, is still going:
/// it says `running`, from a process other than this one (whose own run is
/// in no other entry), alive, and it was written within [`RUNNING_IDLE`].
pub fn still_running(record: &TaskRecord, written: Option<SystemTime>) -> bool {
    let recent = written.is_some_and(|t| {
        SystemTime::now()
            .duration_since(t)
            .map_or(true, |ago| ago < RUNNING_IDLE)
    });
    record.status == "running" && record.pid != std::process::id() && alive(record.pid) && recent
}

/// The message of an error a task ended with, without the traceback its
/// display leads with: its `error: ` line, else its first.
pub fn error_line(text: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix("error: "))
        .or_else(|| text.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// `time` as RFC 3339 in UTC, to the millisecond.
pub fn timestamp(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A record on disk, kept up to date as the task goes.
#[derive(Debug)]
pub struct RecordFile {
    path: PathBuf,
    record: Mutex<TaskRecord>,
    started: SystemTime,
    /// The values of its secret flags, from the command line as typed: what
    /// is written after an eviction is scrubbed of them.
    secrets: Vec<String>,
    /// The git details, read beside the task (see [`read_git`]): the commit
    /// and branch, then whether the tree was dirty.
    git: Mutex<Option<Receiver<GitPart>>>,
    /// What [`RecordFile::peek_git`] has taken from `git` so far, which
    /// [`RecordFile::git_details`] goes on from.
    git_seen: Mutex<Option<Git>>,
    /// What [`RecordFile::git_details`] read from `git`, kept for every caller after.
    git_read: Mutex<Option<Option<Git>>>,
}

impl RecordFile {
    /// Start the record at `dir/task.json`, written now, the git details of
    /// `git_root` read in the background.
    pub fn begin(
        dir: &Path,
        record: TaskRecord,
        git_root: Option<PathBuf>,
    ) -> io::Result<Arc<Self>> {
        let file = Self::unsaved(dir, record, spawn_git_read(git_root));
        file.save()?;
        Ok(file)
    }

    /// Write `record`, a run that ended before its task began, at
    /// `dir/task.json` once, whole: with the git details of `git_root` that
    /// come within [`GIT_WAIT`].
    pub fn write_ended(
        dir: &Path,
        record: TaskRecord,
        git_root: Option<PathBuf>,
    ) -> io::Result<()> {
        let file = Self::unsaved(dir, record, spawn_git_read(git_root));
        let git = file.git_details();
        file.record.lock().unwrap().git = git;
        file.save()
    }

    /// [`begin`](Self::begin), the git details taken from `git`.
    #[cfg(test)]
    fn begin_with(
        dir: &Path,
        record: TaskRecord,
        git: Option<Receiver<GitPart>>,
    ) -> io::Result<Arc<Self>> {
        let file = Self::unsaved(dir, record, git);
        file.save()?;
        Ok(file)
    }

    /// The record at `dir/task.json`, not yet written, its git details
    /// taken from `git`, as started now.
    fn unsaved(dir: &Path, mut record: TaskRecord, git: Option<Receiver<GitPart>>) -> Arc<Self> {
        let secrets = record.secret_values();
        if record.argv_redacted {
            // Begun redacted ([`recorded_argv`]'s fallback): its secret
            // flags' values go too, read above for the files to redact.
            record.argv = redact_argv(&record.argv, &record.secret_flags, &record.value_shorts);
            record.typed_argv.clear();
        }
        Arc::new(Self {
            path: dir.join(FILE_NAME),
            record: Mutex::new(record),
            started: SystemTime::now(),
            secrets,
            git: Mutex::new(git),
            git_seen: Mutex::new(None),
            git_read: Mutex::new(None),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// When the record began, as the task's start.
    pub fn started(&self) -> SystemTime {
        self.started
    }

    /// The run's secret values as the record began: its secret flags' and
    /// its typed variables' ([`TaskRecord::secret_values`]), which its
    /// record and output files redact.
    pub fn secrets(&self) -> &[String] {
        &self.secrets
    }

    /// Change the record and write it.
    pub fn update(&self, f: impl FnOnce(&mut TaskRecord)) {
        f(&mut self.record.lock().unwrap());
        if let Err(e) = self.save() {
            tracing::debug!("could not write {}: {e}", self.path.display());
        }
    }

    /// Change the record and write it, or, if it cannot be written, put
    /// the record kept back as it was and say why. The change, its write
    /// and its undoing hold the entry's lock and the record throughout, so
    /// no other write carries it to disk meanwhile.
    pub fn try_update(&self, f: impl FnOnce(&mut TaskRecord)) -> io::Result<()> {
        with_entry_lock(self.dir(), || {
            let mut record = self.record.lock().unwrap();
            let before = record.clone();
            f(&mut record);
            self.save_locked(&mut record)
                .inspect_err(|_| *record = before)
        })
    }

    /// A copy of the record as it stands.
    pub fn snapshot(&self) -> TaskRecord {
        self.record.lock().unwrap().clone()
    }

    /// Note what the task's `output.ansi` holds ([`TaskRecord::output_count`]),
    /// for [`RecordFile::end`] to write.
    pub fn note_output_count(&self, count: OutputCount) {
        self.record.lock().unwrap().output_count = Some(count);
    }

    /// The git details read beside the task ([`read_git`]): what had come
    /// within [`GIT_WAIT`] of the first call, which every later call (the
    /// task's end, a forced end beside it, a hand-over) gets too; None when
    /// nothing had.
    pub fn git_details(&self) -> Option<Git> {
        let mut read = self.git_read.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(git) = read.as_ref() {
            return git.clone();
        }
        // The channel first, then what a peek took from it: a peek drains
        // it holding both, so it never splits a message from this read.
        let rx = self.git.lock().unwrap().take();
        let seen = self.git_seen.lock().unwrap().take();
        let git = match rx {
            Some(rx) => {
                let head = match seen {
                    Some(git) => Some(git),
                    None => match rx.recv_timeout(GIT_WAIT) {
                        Ok(GitPart::Head(git)) => Some(git),
                        _ => None,
                    },
                };
                head.map(|mut git| {
                    if git.dirty.is_none()
                        && let Ok(GitPart::Dirty(dirty)) = rx.try_recv()
                    {
                        git.dirty = Some(dirty);
                    }
                    git
                })
            }
            None => seen,
        };
        *read = Some(git.clone());
        git
    }

    /// The git details that have come so far, without waiting for the rest
    /// or fixing them: a later [`git_details`](Self::git_details) (the
    /// task's end) still takes what comes within its wait, so a reader
    /// while the task runs (`ctx.std.history.get()` of its own entry) never
    /// leaves the record without a `git status` that comes late.
    pub fn peek_git(&self) -> Option<Git> {
        if let Some(git) = self
            .git_read
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            return git.clone();
        }
        let rx = self.git.lock().unwrap();
        let mut seen = self.git_seen.lock().unwrap();
        if let Some(rx) = rx.as_ref() {
            while let Ok(part) = rx.try_recv() {
                match part {
                    GitPart::Head(git) => *seen = Some(git),
                    GitPart::Dirty(dirty) => {
                        if let Some(git) = seen.as_mut() {
                            git.dirty = Some(dirty);
                        }
                    }
                }
            }
        }
        seen.clone()
    }

    /// The task's end: how long it ran (`duration`, its closing line's,
    /// which leaves out the screen held for its reader; `ended` is the start
    /// and that), how it ended (its error and closing line with any URL's
    /// credentials stripped), the git details if they have come. Of the
    /// dropped builds' folders still being removed
    /// ([`DroppedBuilds::removing`]), those already gone are forgotten.
    pub fn end(
        &self,
        duration: Duration,
        exit_code: Option<u8>,
        conclusion: String,
        error: String,
        cancelled: bool,
    ) {
        let git = self.git_details();
        self.update(|r| {
            r.status = "ended".into();
            r.ended = Some(timestamp(self.started + duration));
            r.duration_ms = Some(duration.as_millis() as u64);
            r.exit_code = exit_code;
            // URL credentials go at once, as the command line's are shown.
            r.conclusion = bazel::bes::redact::redact_url_creds(&conclusion).into_owned();
            r.error = bazel::bes::redact::redact_url_creds(&error).into_owned();
            r.cancelled = cancelled;
            if git.is_some() {
                r.git = git;
            }
            if let Some(d) = r.dropped.as_mut() {
                let entry = self.dir();
                d.removing
                    .retain(|&n| fs::symlink_metadata(super::history::bazel_dir(entry, n)).is_ok());
            }
        });
    }

    /// Write the record, holding its entry's lock ([`with_entry_lock`]),
    /// which a prune's eviction holds too, so neither writes over the other,
    /// `display` set to how the TUI shows this run when it does
    /// ([`crate::engine::bridge::display`]), and, once it ended,
    /// `closing_line_printed` to whether its closing line was printed, for
    /// a bridged child.
    /// One a prune evicted meanwhile (a run silent past [`RUNNING_IDLE`],
    /// taken for a crash's) stays evicted: the eviction is taken in first,
    /// and whatever is written after it (an error, the line the task ended
    /// on) is scrubbed of the secrets, its log paths kept only for files
    /// still there.
    fn save(&self) -> io::Result<()> {
        with_entry_lock(self.dir(), || {
            self.save_locked(&mut self.record.lock().unwrap())
        })
    }

    /// The entry folder `task.json` is in.
    fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    /// [`save`](Self::save)'s write of `record`, the entry's lock already
    /// held.
    fn save_locked(&self, record: &mut TaskRecord) -> io::Result<()> {
        let dir = self.dir();
        if record.evicted.is_none()
            && let Some(evicted) = read(&self.path).and_then(|on_disk| on_disk.evicted)
        {
            record.evict(SystemTime::now());
            record.evicted = Some(evicted);
        }
        // A value the TUI's variables gave is never kept; a secret flag's
        // until the files go, or from the start for a command line begun
        // redacted.
        let values = if record.evicted.is_some() || record.argv_redacted {
            &self.secrets
        } else {
            &record.values
        };
        let text = scrub(&[record.error.clone(), record.conclusion.clone()], values);
        (record.error, record.conclusion) = (text[0].clone(), text[1].clone());
        if record.evicted.is_some() {
            // Only the paths the eviction took the files of: a build
            // after it has logs of its own.
            for b in &mut record.bazel {
                if let Some(s) = b.summary.as_mut() {
                    for f in &mut s.failures {
                        f.logs.retain(|log| dir.join(log).exists());
                    }
                }
            }
        }
        if let Some(display) = crate::engine::bridge::display() {
            record.display = display.into();
        }
        if record.status == "ended" {
            record.closing_line_printed = crate::engine::bridge::closing_line_printed();
        }
        let text = serde_json::to_vec_pretty(&*record)?;
        write_private(&self.path, &text)?;
        // One a process that exited at once left, cut short between writing
        // its temp file and renaming it, goes with this write.
        crate::engine::history::sweep_temps(dir, "task", STALE_TEMP);
        Ok(())
    }
}

/// How old a temp file of [`write_private`]'s must be to be taken for one
/// a writer left: one that is writing has it for a moment.
pub(crate) const STALE_TEMP: Duration = Duration::from_secs(60);

/// Run `f` holding an exclusive lock on the entry folder `dir` (an advisory
/// `flock` of the folder itself, so no file of its own is left in it): the
/// record's writer and a prune's eviction each read and write it whole
/// under it. Without a lock to be had, `f` runs anyway.
pub fn with_entry_lock<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    #[cfg(unix)]
    {
        let lock = fs::File::open(dir)
            .ok()
            .and_then(|d| nix::fcntl::Flock::lock(d, nix::fcntl::FlockArg::LockExclusive).ok());
        let out = f();
        drop(lock);
        out
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        f()
    }
}

/// Replace `path` whole with `bytes`, readable by this user alone, through a
/// temp file beside it, synced to disk, renamed over it.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        // On disk before it takes the name: a crash after the rename never
        // leaves the name on an empty file.
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Read the record at `path`; None when it is missing, unreadable, or of a
/// newer schema.
pub fn read(path: &Path) -> Option<TaskRecord> {
    let record: TaskRecord = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (record.schema <= SCHEMA).then_some(record)
}

/// What [`read_git`] sends, in this order.
#[derive(Debug, PartialEq)]
enum GitPart {
    Head(Git),
    Dirty(bool),
}

/// [`read_git`] of `git_root` on a thread of its own, its answers on the
/// returned channel; None without a root.
fn spawn_git_read(git_root: Option<PathBuf>) -> Option<Receiver<GitPart>> {
    git_root.map(|root| {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("history-git".into())
            .spawn(move || read_git(&root, &tx));
        rx
    })
}

/// Send the repository's commit and branch, then whether tracked files
/// differ, from `git`; nothing outside a repository, on a branch with no
/// commit yet, or without git. Run beside the task, so it never delays its
/// start.
///
/// Two git calls: `rev-parse` for the commit and `HEAD`'s ref together,
/// sent as soon as it answers, then `git status`, which can take seconds in
/// a large repository.
fn read_git(root: &Path, tx: &mpsc::Sender<GitPart>) {
    read_git_with(root, tx, || Command::new("git"));
}

/// The variables that locate a repository or its parts (its git directory,
/// work tree, index, objects), which git itself clears to enter another
/// repository (a submodule): those `git rev-parse --local-env-vars` lists,
/// less its config ones, which carry settings a caller passes on purpose
/// (`safe.directory`). Inherited from whatever ran the CLI (a git hook sets
/// `GIT_DIR`), they would point the calls at that repository instead of
/// `root`.
const GIT_LOCAL_ENV_VARS: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// `cmd`, a git command, made to run in the repository at `root` whatever
/// the caller's environment names: less [`GIT_LOCAL_ENV_VARS`], with no
/// optional locks (`git status` would otherwise take the index's lock to
/// refresh it, and a `git commit` of the user's at once fail), stdin and
/// stderr closed.
pub(crate) fn git_in(mut cmd: Command, root: &Path) -> Command {
    for var in GIT_LOCAL_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(root)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd
}

/// What `git <args>`, started from `cmd` in `root` ([`git_in`]), wrote to
/// stdout, trimmed (empty for nothing); None when it fails.
pub(crate) fn git_output(cmd: Command, root: &Path, args: &[&str]) -> Option<String> {
    let out = git_in(cmd, root).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// [`read_git`], each git command started from `git()` ([`git_output`]).
fn read_git_with(root: &Path, tx: &mpsc::Sender<GitPart>, git: impl Fn() -> Command) {
    let git = |args: &[&str]| -> Option<String> { git_output(git(), root, args) };
    // The commit, then `HEAD`'s ref (`HEAD` itself when detached).
    let Some(head) = git(&["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"]) else {
        return;
    };
    let mut lines = head.lines();
    let Some(commit) = lines.next().map(str::trim).filter(|c| !c.is_empty()) else {
        return;
    };
    let branch = lines
        .next()
        .and_then(|r| r.trim().strip_prefix("refs/heads/"))
        .map(str::to_owned);
    let _ = tx.send(GitPart::Head(Git {
        commit: commit.to_owned(),
        branch,
        dirty: None,
    }));
    if let Some(status) = git(&["status", "--porcelain", "--untracked-files=no"]) {
        let _ = tx.send(GitPart::Dirty(!status.trim().is_empty()));
    }
}

/// A Bazel invocation's place in the record, kept up to date as it ends.
#[derive(Debug)]
pub struct BazelSlot {
    file: Arc<RecordFile>,
    /// Its [`number`](BazelRecord::number): its record is found by it, its
    /// place in the list changing as older ones are dropped.
    number: u32,
    /// Its history folder, where the kept logs' indexes are.
    folder: Option<PathBuf>,
    /// The reader of its summary, joined once its stream is over.
    tally: Mutex<Option<JoinHandle<Summary>>>,
    /// The sink keeping its logs, whose indexes the summary's failures are
    /// matched with: joined first.
    keep: Mutex<Option<JoinHandle<bazel::fanout::SinkOutcome>>>,
    /// Whether [`summarize`](Self::summarize) has begun, or the build
    /// [`failed`](Self::failed) to get going: no other call writes anything.
    summarized: AtomicBool,
    /// Bazel's id for the invocation, once its summary is read.
    invocation_id: std::sync::OnceLock<String>,
}

impl BazelSlot {
    /// Add `record` to the record, numbered next.
    pub fn new(file: Arc<RecordFile>, record: BazelRecord, folder: Option<PathBuf>) -> Arc<Self> {
        let mut number = 0;
        file.update(|r| {
            number = r.builds_run() + 1;
            r.bazel.push(BazelRecord { number, ..record });
        });
        Arc::new(Self {
            file,
            number,
            folder,
            tally: Mutex::new(None),
            keep: Mutex::new(None),
            summarized: AtomicBool::new(false),
            invocation_id: std::sync::OnceLock::new(),
        })
    }

    /// Bazel's id for the invocation (`BuildStarted.uuid`), once
    /// [`summarize`](Self::summarize) has read it from the build event
    /// stream.
    pub fn invocation_id(&self) -> Option<String> {
        self.invocation_id.get().cloned()
    }

    /// Whether [`summarize`](Self::summarize) has begun, or the build
    /// [`failed`](Self::failed) to get going: no later call to either
    /// writes anything, so the task need not hold the slot for its end.
    pub fn is_summarized(&self) -> bool {
        self.summarized.load(Ordering::SeqCst)
    }

    /// The sink keeping its logs, to join before matching failures with them.
    pub fn keep_with(&self, keep: JoinHandle<bazel::fanout::SinkOutcome>) {
        *self.keep.lock().unwrap() = Some(keep);
    }

    /// Read its summary from `tally`.
    pub fn summarize_from(&self, tally: JoinHandle<Summary>) {
        *self.tally.lock().unwrap() = Some(tally);
    }

    /// Its client exited with `exit_code`.
    pub fn exited(&self, exit_code: Option<i32>, sink_invocation_id: String) {
        let now = timestamp(SystemTime::now());
        self.file.update(|r| {
            if let Some(b) = r.bazel.iter_mut().find(|b| b.number == self.number)
                && b.ended.is_none()
            {
                b.ended = Some(now);
                b.exit_code = exit_code;
                b.sink_invocation_id = sink_invocation_id;
            }
        });
    }

    /// What its trace profile said, as the build scrubbed it of the run's
    /// secrets (`Summary::scrubbed`), kept in its record. Nothing for a
    /// build dropped from the record meanwhile.
    pub fn profiled(&self, profile: &bazel::profile::summary::Summary) {
        self.file.update(|r| {
            if let Some(b) = r.bazel.iter_mut().find(|b| b.number == self.number) {
                b.profile = Some(profile.clone());
            }
        });
    }

    /// It failed to get going, for `reason`, and its client was stopped: no
    /// summary will come.
    pub fn failed(&self, reason: &str) {
        self.summarized.store(true, Ordering::SeqCst);
        let now = timestamp(SystemTime::now());
        self.file.update(|r| {
            if let Some(b) = r.bazel.iter_mut().find(|b| b.number == self.number) {
                b.ended = Some(now);
                b.error = reason.to_owned();
            }
        });
    }

    /// Its stream is over: the keep sink joined, then the summary, its
    /// failures given the logs the history kept; a build dropped from the
    /// record meanwhile has its counts added to the dropped ones'. With
    /// `only_if_done`, a summary or a keep sink still at work is left (the
    /// task is ending without waiting for the build).
    pub fn summarize(&self, only_if_done: bool) {
        let mut tally = self.tally.lock().unwrap();
        let mut keep = self.keep.lock().unwrap();
        if only_if_done
            && (!tally.as_ref().is_some_and(|t| t.is_finished())
                || keep.as_ref().is_some_and(|k| !k.is_finished()))
        {
            return;
        }
        self.summarized.store(true, Ordering::SeqCst);
        if let Some(keep) = keep.take() {
            let _ = keep.join();
        }
        drop(keep);
        let Some(Ok(mut summary)) = tally.take().map(JoinHandle::join) else {
            return;
        };
        drop(tally);
        if !summary.invocation_id.is_empty() {
            let _ = self.invocation_id.set(summary.invocation_id.clone());
        }
        if let Some(folder) = &self.folder {
            attach_logs(&mut summary, folder);
        }
        self.file.update(|r| {
            if let Some(b) = r.bazel.iter_mut().find(|b| b.number == self.number) {
                b.summary = Some(summary);
            } else if let Some(d) = r.dropped.as_mut().filter(|d| d.holds(self.number)) {
                d.add_summary(&summary);
            }
        });
    }
}

/// Give each failure the logs its build's history folder kept for it, from
/// the indexes there (`actions.json`, `testlogs.json`), as paths relative to
/// the task's entry. An action's are matched by label and mnemonic in order,
/// among the last build attempt's entries (`build_attempt`, the last being
/// the index's `build_attempts`: a build Bazel restarted in place lists
/// every attempt's); a test attempt's by label, run, shard and attempt, the
/// last entry that matches.
fn attach_logs(summary: &mut Summary, folder: &Path) {
    let Some(entry) = folder.parent().and_then(Path::parent) else {
        return;
    };
    let rel = |p: &str| {
        folder
            .join(p)
            .strip_prefix(entry)
            .map(|p| p.to_string_lossy().into_owned())
            .ok()
    };
    let index = |name: &str, key: &str| -> Vec<serde_json::Value> {
        fs::read(folder.join(name))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get(key).and_then(|a| a.as_array()).cloned())
            .unwrap_or_default()
    };
    let str_of =
        |v: &serde_json::Value, k: &str| v.get(k).and_then(|s| s.as_str()).unwrap_or("").to_owned();
    let mnemonic_of = |a: &serde_json::Value| match str_of(a, "mnemonic") {
        m if m.is_empty() => "Action".to_owned(),
        m => m,
    };
    // A build Bazel restarted in place lists every attempt's actions; the
    // summary is its last, so only the last attempt's are matched, in
    // order, as the summary lists its first failures when it cuts the list.
    let attempt_of =
        |a: &serde_json::Value| a.get("build_attempt").and_then(|n| n.as_u64()).unwrap_or(0);
    let actions_index = fs::read(folder.join("actions.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let failed: Vec<serde_json::Value> = index("actions.json", "actions")
        .into_iter()
        .filter(|a| a.get("success").and_then(|s| s.as_bool()) == Some(false))
        .collect();
    // The index says how many attempts there were: the last may have kept
    // none of a key's failures (one that wrote no output).
    let last = actions_index
        .as_ref()
        .and_then(|i| i.get("build_attempts"))
        .and_then(|n| n.as_u64())
        .unwrap_or_else(|| failed.iter().map(attempt_of).max().unwrap_or(0));
    let mut actions: Vec<serde_json::Value> = failed
        .into_iter()
        .filter(|a| attempt_of(a) == last)
        .collect();
    let tests = index("testlogs.json", "tests");
    let int_of = |v: &serde_json::Value, k: &str| v.get(k).and_then(|s| s.as_i64()).unwrap_or(0);
    for f in &mut summary.failures {
        match f.kind.as_str() {
            "action" => {
                let at = actions
                    .iter()
                    .position(|a| str_of(a, "label") == f.label && mnemonic_of(a) == f.detail);
                if let Some(at) = at {
                    let a = actions.remove(at);
                    for stream in ["stderr", "stdout"] {
                        if let Some(p) = a.get(stream).and_then(|s| s.as_str()).and_then(rel) {
                            f.logs.push(p);
                        }
                    }
                }
            }
            "test" => {
                let Some((run, shard, attempt)) = f.attempt else {
                    continue;
                };
                // The last attempt's, as the summary is.
                let found = tests.iter().rev().find(|t| {
                    str_of(t, "label") == f.label
                        && int_of(t, "run") == run as i64
                        && int_of(t, "shard") == shard as i64
                        && int_of(t, "attempt") == attempt as i64
                });
                if let Some(files) = found
                    .and_then(|t| t.get("files"))
                    .and_then(|m| m.as_object())
                {
                    let mut names: Vec<&String> = files.keys().collect();
                    names.sort_by_key(|n| (n.as_str() != "test.log", n.as_str().to_owned()));
                    for name in names {
                        if let Some(p) = files[name].as_str().and_then(rel) {
                            f.logs.push(p);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// A record keeps a profile summary small: the longest steps in their
    /// order, the rest counted; each description cut short; no empty value
    /// or zero breakdown field. It reads back as the summary it kept.
    #[test]
    fn a_kept_profile_is_compact_and_reads_back() {
        use bazel::profile::summary::{Breakdown, CriticalPath, Step, Summary};
        let step = |i: u64| Step {
            description: if i == 49 {
                format!("Compiling {}.c", "x".repeat(200))
            } else {
                format!("Compiling {i}.c")
            },
            mnemonic: Some("CppCompile".into()),
            label: i.is_multiple_of(2).then(|| format!("//a:{i}")),
            ms: i,
            start_ms: i as i64,
            breakdown: Some(Breakdown {
                local_ms: i as u32,
                ..Default::default()
            }),
        };
        let profile = Summary {
            critical_path: Some(CriticalPath {
                ms: 1,
                steps: (0..50).map(step).collect(),
                steps_omitted: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        let record = BazelRecord {
            profile: Some(profile),
            ..Default::default()
        };
        let json = serde_json::to_value(&record).unwrap();
        let cp = &json["profile"]["critical_path"];
        let steps = cp["steps"].as_array().unwrap();
        let kept: Vec<u64> = steps.iter().map(|s| s["ms"].as_u64().unwrap()).collect();
        assert_eq!(kept, (35..50).collect::<Vec<_>>(), "the longest, in order");
        assert_eq!(cp["steps_omitted"], 3 + 35);
        assert_eq!(steps[0]["description"], "Compiling 35.c");
        assert_eq!(
            steps[1]["description"], "Compiling 36.c",
            "kept beside a label"
        );
        assert_eq!(steps[0]["breakdown"], serde_json::json!({"local_ms": 35}));
        for empty in ["slowest", "mnemonics", "phases", "time", "bazel_version"] {
            assert!(json["profile"].get(empty).is_none(), "{empty}: {json}");
        }
        let long = steps[14]["description"].as_str().unwrap();
        assert_eq!(
            (long.chars().count(), long.ends_with('…')),
            (KEPT_DESCRIPTION, true),
            "cut short"
        );
        let back: BazelRecord = serde_json::from_value(json).unwrap();
        let back = back.profile.unwrap().critical_path.unwrap();
        assert_eq!(back.steps.len(), 15);
        assert_eq!(back.steps[0].breakdown.unwrap().local_ms, 35);
        assert_eq!(back.steps[0].breakdown.unwrap().queue_ms, 0);
    }

    /// A temp file a writer left beside the record goes with the next
    /// write, once it is old enough to be no writer's; a fresh one stays.
    #[test]
    fn a_stale_temp_beside_the_record_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.json");
        let stale = dir.path().join("task.0000.tmp");
        let fresh = dir.path().join("task.1111.tmp");
        for p in [&stale, &fresh] {
            fs::write(p, b"{").unwrap();
        }
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(SystemTime::now() - 2 * STALE_TEMP)
            .unwrap();
        write_private(&path, b"{}").unwrap();
        crate::engine::history::sweep_temps(dir.path(), "task", STALE_TEMP);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(path.exists());
    }

    /// Each spelling of a secret flag hides its value, and no other flag's
    /// (`--pins`, one after `--`) is taken for it. Those names read as no
    /// secret's, so the shown rule's name test plays no part; a secret flag
    /// whose name reads as one (`--token`) is hidden once, by both.
    #[test]
    fn secret_flags_are_redacted_in_every_spelling() {
        let secrets = s(&["--pin", "-p", "--deploy:pin", "--token"]);
        let argv = s(&[
            "aspect",
            "deploy",
            "--pin=abc",
            "--pin",
            "def",
            "-p",
            "ghi",
            "-pjkl",
            "--pins=keep",
            "--deploy:pin=mno",
            "--token",
            "tok1",
            "--token=tok2",
            "--remote_header",
            "Authorization: Bearer x",
            "--",
            "--pin=passed-on",
        ]);
        let r = bazel::bes::redact::REDACTED;
        assert_eq!(
            redact_argv(&argv, &secrets, &[]),
            vec![
                "aspect".to_string(),
                "deploy".into(),
                format!("--pin={r}"),
                "--pin".into(),
                r.into(),
                "-p".into(),
                r.into(),
                format!("-p{r}"),
                "--pins=keep".into(),
                format!("--deploy:pin={r}"),
                "--token".into(),
                r.into(),
                format!("--token={r}"),
                "--remote_header".into(),
                format!("Authorization:{r}"),
                "--".into(),
                "--pin=passed-on".into(),
            ]
        );
    }

    /// A secret short flag in a cluster, and the secret's value passed on
    /// elsewhere on the command line, as another flag's.
    #[test]
    fn a_secret_is_redacted_in_a_cluster_and_wherever_it_is_passed_on() {
        let secrets = s(&["-t", "--token"]);
        let r = bazel::bes::redact::REDACTED;
        assert_eq!(
            redact_argv(
                &s(&[
                    "x",
                    "-vtS3CRET",
                    "-vt",
                    "OTHER1",
                    "-t=EQUALS",
                    "--bazel-flag=--define=T=S3CRET"
                ]),
                &secrets,
                &[]
            ),
            vec![
                "x".to_string(),
                format!("-vt{r}"),
                "-vt".into(),
                r.into(),
                format!("-t={r}"),
                format!("--bazel-flag=--define=T={r}"),
            ]
        );
        assert_eq!(
            secret_values(&s(&["--token", "abcd", "-tefgh"]), &secrets, &[]),
            ["abcd", "efgh"]
        );
        assert_eq!(
            secret_values(&s(&["-//pkg/test:all", "--", "-tx"]), &secrets, &[]),
            Vec::<String>::new(),
            "a negative pattern is no cluster, and nothing after `--` is a flag"
        );
        // Named as no secret, so the shown rule plays no part.
        let bare = s(&["--pin=", "-p="]);
        assert_eq!(
            redact_argv(
                &s(&["x", "--pin", "//app:all", "--pin=abcd", "-pv", "-p=efgh"]),
                &bare,
                &[]
            ),
            vec![
                "x".to_string(),
                "--pin".into(),
                "//app:all".into(),
                format!("--pin={r}"),
                "-pv".into(),
                format!("-p={r}"),
            ],
            "a flag that may be bare takes a value only after `=`"
        );
        assert_eq!(
            redact_argv(
                &s(&["deploy", "-mtest-release", "-vmt"]),
                &secrets,
                &s(&["-m"])
            ),
            vec!["deploy".to_string(), "-mtest-release".into(), "-vmt".into()],
            "a value-taking short flag takes the rest of its cluster"
        );
        assert_eq!(
            redact_argv(
                &s(&["deploy", "-ot", "S3CRET", "-o=xtyz"]),
                &secrets,
                &s(&["-o="])
            ),
            vec![
                "deploy".to_string(),
                "-ot".into(),
                r.into(),
                "-o=xtyz".into()
            ],
            "one that may be bare takes a value only after `=`"
        );
        assert_eq!(
            redact_argv(
                &s(&["deploy", "-kt", "S3CRET", "-ktOTHER9"]),
                &s(&["-k=", "-t"]),
                &[]
            ),
            vec![
                "deploy".to_string(),
                "-kt".into(),
                r.into(),
                format!("-kt{r}")
            ],
            "a bare secret before another: the other takes the value"
        );
        let failed = TaskRecord {
            argv: s(&["aspect", "--token=S3CRET"]),
            secret_flags: s(&["--token"]),
            error: "fail: token S3CRET rejected".into(),
            conclusion: "Rejected S3CRET".into(),
            ..Default::default()
        };
        let shown = failed.redacted();
        assert_eq!(
            (shown.error.as_str(), shown.conclusion.as_str()),
            (
                format!("fail: token {r} rejected").as_str(),
                format!("Rejected {r}").as_str()
            )
        );
        assert_eq!(
            scrub(&s(&["--define=K=abcd", "a=abc"]), &s(&["abcd", "abc"])),
            vec![format!("--define=K={r}"), "a=abc".into()],
            "too short a value is left alone"
        );
    }

    #[test]
    fn a_record_is_written_whole_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let record = TaskRecord {
            schema: SCHEMA,
            status: "running".into(),
            argv: s(&["aspect", "build", "--token=x"]),
            secret_flags: s(&["--token"]),
            ..Default::default()
        };
        let file = RecordFile::begin(dir.path(), record, None).unwrap();
        file.end(
            Duration::from_millis(5),
            Some(3),
            "Build failed".into(),
            String::new(),
            false,
        );
        let read = read(file.path()).unwrap();
        assert_eq!(
            (
                read.status.as_str(),
                read.exit_code,
                read.conclusion.as_str()
            ),
            ("ended", Some(3), "Build failed")
        );
        assert_eq!(read.argv[2], "--token=x", "kept as typed");
        assert!(read.redacted().argv[2].contains("REDACTED"));
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, [std::ffi::OsString::from(FILE_NAME)]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(file.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// A typed word names a variable only by an unescaped `$NAME` or
    /// `${NAME}`; it expands back with its escapes read, giving the values,
    /// or names the variable that is unset.
    #[test]
    fn typed_words_name_and_expand_their_variables() {
        for (word, names) in [
            ("$TOKEN", true),
            ("--x=${A}_rc", true),
            ("a\\\\$B", true),
            ("a\\$b", false),
            ("$1", false),
            ("${A", false),
            ("a$", false),
            ("plain", false),
        ] {
            assert_eq!(names_variable(word), names, "{word}");
        }
        let var = |n: &str| (n == "A").then(|| "v a l".to_owned());
        assert_eq!(
            expand_typed("--x=${A}_rc", var).unwrap(),
            ("--x=v a l_rc".to_owned(), vec!["v a l".to_owned()])
        );
        assert_eq!(expand_typed("a\\\\$A\\$A", var).unwrap().0, "a\\v a l$A");
        assert_eq!(
            expand_typed("$NOPE", var).unwrap_err().to_string(),
            "NOPE is unset"
        );
        for word in ["a$b", "back\\slash", "plain"] {
            let typed = typed_form(word);
            assert!(!names_variable(&typed));
            assert_eq!(
                expand_typed(&typed, var).unwrap(),
                (word.to_owned(), vec![])
            );
        }
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    /// The typed words are kept for a run only where each matches its word
    /// (in typed form) or names a variable, the program as it ran; the
    /// values always, as secrets. Read from its JSON alone.
    #[test]
    fn typed_words_are_kept_only_where_they_match_the_run() {
        let typed = TypedLine::parse(
            r#"{"words": ["aspect", "build", "--token=$TOKEN", "a\\$b"], "values": ["s3cr3t"]}"#,
        )
        .unwrap();
        let run = words(&["/bin/aspect", "build", "--token=s3cr3t", "a$b"]);
        let mut want = typed.words.clone();
        want[0] = "/bin/aspect".into();
        assert_eq!(typed.for_run(&run).words, want, "the program as it ran");
        assert_eq!(typed.for_run(&run).values, words(&["s3cr3t"]));
        for other in [
            words(&["aspect", "build", "--token=s3cr3t"]),
            words(&["aspect", "test", "--token=s3cr3t", "a$b"]),
            words(&["aspect", "build", "--token=s3cr3t", r"a\$b"]),
        ] {
            let got = typed.for_run(&other);
            assert_eq!(
                (got.words, got.values),
                (vec![], words(&["s3cr3t"])),
                "{other:?}"
            );
        }
        assert_eq!(TypedLine::parse(&typed.to_json()), Some(typed));
        assert!(TypedLine::parse(r#"["aspect"]"#).is_none());
        assert!(TypedLine::parse(r#"{"words": [1]}"#).is_none());
    }

    /// A run typed with variables keeps none of their values: not in `argv`
    /// on disk, nor anywhere shown; its typed words survive the
    /// redaction, each other word as `argv`'s redacted, in typed form.
    /// Where the words cannot be matched, each word that holds a value,
    /// however short, is redacted whole and the command line is redacted
    /// from the start, its secret flags' values with it.
    #[test]
    fn a_typed_runs_values_are_never_kept() {
        let argv = words(&[
            "aspect",
            "build",
            "--token=s3cr3t-tok",
            "--define=X=pl4in-val",
            "--key=lit",
            "a$b",
        ]);
        let typed = TypedLine {
            words: words(&[
                "aspect",
                "build",
                "--token=$TOKEN",
                "--define=X=$V",
                "--key=lit",
                "a\\$b",
            ]),
            values: words(&["s3cr3t-tok", "pl4in-val"]),
        };
        let (kept, whole) = recorded_argv(&argv, &typed);
        assert!(!whole);
        assert_eq!(kept[2..4], ["--token=<REDACTED>", "--define=X=<REDACTED>"]);
        assert_eq!(kept[4..], argv[4..]);
        let mut record = TaskRecord {
            argv: kept,
            secret_flags: vec!["--key".into()],
            typed_argv: typed.words.clone(),
            values: typed.values.clone(),
            ..Default::default()
        };
        let json = serde_json::to_string(&record).unwrap();
        for never in ["s3cr3t-tok", "pl4in-val", "\"values\""] {
            assert!(!json.contains(never), "{never}: {json}");
        }
        record.error = "failed with s3cr3t-tok".into();
        let shown = record.redacted();
        assert_eq!(
            shown.typed_argv,
            [
                "aspect",
                "build",
                "--token=$TOKEN",
                "--define=X=$V",
                "--key=<REDACTED>",
                "a\\$b"
            ]
        );
        assert_eq!(shown.error, "failed with <REDACTED>");
        assert!(shown.values.is_empty());

        // Unmatched: each word holding a value redacted whole, a short one
        // too, and the record begun redacted.
        let short = TypedLine {
            words: vec![],
            values: words(&["ab"]),
        };
        let (kept, whole) = recorded_argv(&words(&["aspect", "build", "--x=ab", "//cd"]), &short);
        assert!(whole);
        assert_eq!(kept, ["aspect", "build", "<REDACTED>", "//cd"]);
        assert_eq!(redact_typed(&typed.words[..2], &argv), Vec::<String>::new());
    }

    /// bash's generated variables ([`GENERATED_VARS`]): ahead of the
    /// environment's value of the name, no secret, and a word naming only
    /// them kept as it ran beside a secret.
    #[test]
    fn generated_variables_expand_and_are_no_secret() {
        let digits = |v: &str| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit());
        let var = |n: &str| Some(format!("env-{n}"));
        let (out, values) = expand_typed("--x=$RANDOM,${EPOCHSECONDS},$TOKEN", var).unwrap();
        let parts: Vec<&str> = out.trim_start_matches("--x=").split(',').collect();
        assert!(digits(parts[0]) && digits(parts[1]), "{out}");
        assert_eq!(
            (parts[2], values),
            ("env-TOKEN", vec!["env-TOKEN".to_owned()])
        );

        let argv = words(&[
            "aspect",
            "build",
            "--t=s3cr3t-tok",
            "--c=12345",
            "--m=s3cr3t-tok,678",
        ]);
        let typed = TypedLine {
            words: words(&[
                "aspect",
                "build",
                "--t=$TOKEN",
                "--c=$RANDOM",
                "--m=$TOKEN,$RANDOM",
            ]),
            values: words(&["s3cr3t-tok"]),
        };
        let (kept, whole) = recorded_argv(&argv, &typed);
        assert!(!whole);
        assert_eq!(
            kept[2..],
            ["--t=<REDACTED>", "--c=12345", "--m=<REDACTED>,<REDACTED>"]
        );
    }

    /// A command line begun redacted ([`recorded_argv`]'s fallback) is
    /// written so from the start, its secret flags' values too, which its
    /// output is still redacted of.
    #[test]
    fn a_command_line_begun_redacted_is_written_so() {
        let dir = tempfile::tempdir().unwrap();
        let record = TaskRecord {
            argv: words(&["aspect", "build", "<REDACTED>", "--key=s3cr3t-k"]),
            argv_redacted: true,
            secret_flags: vec!["--key".into()],
            values: words(&["ab"]),
            ..Default::default()
        };
        let file = RecordFile::begin(dir.path(), record, None).unwrap();
        assert!(file.secrets().iter().any(|s| s == "s3cr3t-k"));
        let on_disk = std::fs::read_to_string(file.path()).unwrap();
        assert!(!on_disk.contains("s3cr3t-k"), "{on_disk}");
        let read: TaskRecord = serde_json::from_str(&on_disk).unwrap();
        assert!(read.argv_redacted);
    }

    #[cfg(unix)]
    #[test]
    fn a_run_is_running_only_from_another_live_process_written_lately() {
        let running = |pid| TaskRecord {
            status: "running".into(),
            pid,
            ..Default::default()
        };
        let now = Some(SystemTime::now());
        // The parent stands in for another live process.
        let parent = std::os::unix::process::parent_id();
        assert!(still_running(&running(parent), now));
        assert!(
            !still_running(&running(std::process::id()), now),
            "this process's own pid, reused"
        );
        let idle = Some(SystemTime::now() - RUNNING_IDLE);
        assert!(!still_running(&running(parent), idle), "silent too long");
        assert!(!still_running(&running(parent), None));
        let ended = TaskRecord {
            pid: parent,
            status: "ended".into(),
            ..Default::default()
        };
        assert!(!still_running(&ended, now));
    }

    #[test]
    fn an_error_is_its_message_not_its_traceback() {
        let text = "Traceback (most recent call last):\n  * a.axl:3, in _impl\nerror: fail: boom\n --> a.axl:3:5\n";
        assert_eq!(error_line(text), "fail: boom");
        assert_eq!(error_line("plain\nmore"), "plain");
    }

    /// A record a prune evicted while its run went on stays evicted when the
    /// run writes it again.
    #[test]
    fn an_eviction_meanwhile_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let record = TaskRecord {
            schema: SCHEMA,
            status: "running".into(),
            argv: s(&["aspect", "--token=S3CRET"]),
            secret_flags: s(&["--token"]),
            ..Default::default()
        };
        let file = RecordFile::begin(dir.path(), record, None).unwrap();
        let mut evicted = read(file.path()).unwrap();
        evicted.evict(SystemTime::UNIX_EPOCH);
        fs::write(file.path(), serde_json::to_vec(&evicted).unwrap()).unwrap();
        // A write takes the eviction in, so the command line it would scrub
        // the end's text with is already redacted.
        file.update(|_| {});
        let kept = dir.path().join("bazel/2/actions/a.stderr");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, b"").unwrap();
        file.update(|r| {
            r.bazel.push(BazelRecord {
                summary: Some(Summary {
                    failures: vec![bazel::bes::sink::summary::Failure {
                        kind: "action".into(),
                        label: "//a".into(),
                        detail: "Genrule".into(),
                        attempt: None,
                        logs: s(&["bazel/2/actions/a.stderr", "bazel/1/gone.stderr"]),
                        flaky: false,
                        blocked_by: vec![],
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            })
        });
        file.end(
            Duration::from_millis(5),
            Some(1),
            "Rejected S3CRET".into(),
            "fail: S3CRET bad".into(),
            false,
        );
        let after = read(file.path()).unwrap();
        assert_eq!(after.evicted.as_deref(), Some("1970-01-01T00:00:00.000Z"));
        assert!(after.argv_redacted && !after.argv[1].contains("S3CRET"));
        assert_eq!((after.status.as_str(), after.exit_code), ("ended", Some(1)));
        assert!(
            !after.error.contains("S3CRET") && !after.conclusion.contains("S3CRET"),
            "written after the eviction, scrubbed: {after:?}"
        );
        assert_eq!(
            after.bazel[0].summary.as_ref().unwrap().failures[0].logs,
            ["bazel/2/actions/a.stderr"],
            "a later build's logs kept, the evicted one's dropped"
        );
    }

    #[test]
    fn url_credentials_in_the_end_text_are_stripped() {
        let dir = tempfile::tempdir().unwrap();
        let file = RecordFile::begin(dir.path(), TaskRecord::default(), None).unwrap();
        file.end(
            Duration::from_millis(5),
            Some(1),
            "Pushed to https://u:tok@reg.example".into(),
            "fail: push to https://u:tok@reg.example failed".into(),
            false,
        );
        let r = read(file.path()).unwrap();
        assert!(
            !r.error.contains("tok") && !r.conclusion.contains("tok"),
            "{r:?}"
        );
    }

    #[test]
    fn a_newer_schema_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(&path, br#"{"schema": 99}"#).unwrap();
        assert_eq!(read(&path), None);
        fs::write(&path, b"not json").unwrap();
        assert_eq!(read(&path), None);
    }

    #[test]
    fn eviction_redacts_the_command_line_and_drops_log_paths() {
        let mut record = TaskRecord {
            argv: s(&["aspect", "--token=x"]),
            secret_flags: s(&["--token"]),
            bazel: vec![BazelRecord {
                summary: Some(Summary {
                    failures: vec![bazel::bes::sink::summary::Failure {
                        kind: "action".into(),
                        label: "//a".into(),
                        detail: "Genrule".into(),
                        attempt: None,
                        logs: s(&["bazel/1/actions/a.stderr"]),
                        flaky: false,
                        blocked_by: vec![],
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            dropped: Some(DroppedBuilds {
                builds: 1,
                removing: vec![3],
                ..Default::default()
            }),
            ..Default::default()
        };
        record.evict(SystemTime::UNIX_EPOCH);
        assert!(record.argv_redacted && record.argv[1].contains("REDACTED"));
        assert_eq!(
            record
                .dropped
                .as_ref()
                .map(|d| (d.builds, d.removing.len())),
            Some((1, 0)),
            "no dropped build's folder left being removed"
        );
        assert!(
            record.bazel[0].summary.as_ref().unwrap().failures[0]
                .logs
                .is_empty()
        );
        assert_eq!(record.evicted.as_deref(), Some("1970-01-01T00:00:00.000Z"));
    }

    #[test]
    fn failures_get_the_logs_the_history_kept() {
        let entry = tempfile::tempdir().unwrap();
        let folder = entry.path().join("bazel/1");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("actions.json"),
            serde_json::to_vec(&serde_json::json!({"actions": [
                {"label": "//a", "mnemonic": "Genrule", "success": true, "stderr": "actions/a/Genrule-1.stderr"},
                {"label": "//a", "mnemonic": "Genrule", "success": false, "stderr": "actions/a/Genrule-2.stderr", "stdout": "actions/a/Genrule-2.stdout"},
            ]}))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            folder.join("testlogs.json"),
            serde_json::to_vec(&serde_json::json!({"tests": [
                {"label": "//t", "run": 1, "shard": 2, "attempt": 1, "files": {"test.xml": "testlogs/t/x", "test.log": "testlogs/t/l"}},
            ]}))
            .unwrap(),
        )
        .unwrap();
        let failure =
            |kind: &str, label: &str, detail: &str, attempt| bazel::bes::sink::summary::Failure {
                kind: kind.into(),
                label: label.into(),
                detail: detail.into(),
                attempt,
                logs: vec![],
                flaky: false,
                blocked_by: vec![],
            };
        let mut summary = Summary {
            failures: vec![
                failure("action", "//a", "Genrule", None),
                failure("test", "//t", "shard 2 · attempt 1", Some((1, 2, 1))),
                failure("test", "//t", "attempt 2", Some((1, 2, 2))),
            ],
            ..Default::default()
        };
        attach_logs(&mut summary, &folder);
        let logs: Vec<&Vec<String>> = summary.failures.iter().map(|f| &f.logs).collect();
        assert_eq!(
            logs,
            [
                &s(&[
                    "bazel/1/actions/a/Genrule-2.stderr",
                    "bazel/1/actions/a/Genrule-2.stdout"
                ]),
                &s(&["bazel/1/testlogs/t/l", "bazel/1/testlogs/t/x"]),
                &vec![],
            ]
        );
    }

    /// A scratch folder for git repositories, with git run in it under no
    /// configuration of the host's: no system or global config file, a
    /// `HOME` of its own, no ambient `GIT_*` variable, and no repository
    /// found above the folder.
    struct Scratch(tempfile::TempDir);

    impl Scratch {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("home")).unwrap();
            Self(dir)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.path().join(rel)
        }

        fn git(&self) -> Command {
            let mut cmd = Command::new("git");
            for (k, _) in std::env::vars_os() {
                if k.to_string_lossy().starts_with("GIT_") {
                    cmd.env_remove(k);
                }
            }
            let home = self.path("home");
            cmd.env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
                .env("GIT_CEILING_DIRECTORIES", self.0.path());
            cmd
        }

        /// Run git with `args` in `dir`, and its stdout.
        fn run(&self, dir: &str, args: &[&str]) -> String {
            let out = self
                .git()
                .current_dir(self.path(dir))
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} in {dir}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        /// A repository at `dir` on `main`, with one commit of `file`.
        fn repo(&self, dir: &str) -> String {
            fs::create_dir(self.path(dir)).unwrap();
            self.run(dir, &["init", "-q", "-b", "main"]);
            fs::write(self.path(dir).join("file"), "one\n").unwrap();
            self.run(dir, &["add", "file"]);
            self.run(dir, &["commit", "-q", "-m", "one"]);
            self.run(dir, &["rev-parse", "HEAD"])
        }

        /// What [`read_git`] sends for `dir`.
        fn read(&self, dir: &str) -> Vec<GitPart> {
            self.read_with(dir, &[])
        }

        /// [`read`](Self::read) with `env` set on each git command as an
        /// inherited environment would be.
        fn read_with(&self, dir: &str, env: &[(&str, std::ffi::OsString)]) -> Vec<GitPart> {
            let (tx, rx) = mpsc::channel();
            read_git_with(&self.path(dir), &tx, || {
                let mut cmd = self.git();
                cmd.envs(env.iter().cloned());
                cmd
            });
            drop(tx);
            rx.into_iter().collect()
        }
    }

    fn head(commit: &str, branch: Option<&str>) -> GitPart {
        GitPart::Head(Git {
            commit: commit.to_owned(),
            branch: branch.map(str::to_owned),
            dirty: None,
        })
    }

    /// The commit and branch, then whether a tracked file differs from the
    /// commit, staged or not; an untracked file does not count.
    #[test]
    fn git_details_are_the_commit_the_branch_and_whether_tracked_files_changed() {
        let scratch = Scratch::new();
        let commit = scratch.repo("repo");
        let clean = [head(&commit, Some("main")), GitPart::Dirty(false)];
        assert_eq!(scratch.read("repo"), clean);
        fs::write(scratch.path("repo/untracked"), "new\n").unwrap();
        assert_eq!(scratch.read("repo"), clean);
        fs::write(scratch.path("repo/file"), "two\n").unwrap();
        let dirty = [head(&commit, Some("main")), GitPart::Dirty(true)];
        assert_eq!(scratch.read("repo"), dirty);
        scratch.run("repo", &["add", "file"]);
        assert_eq!(scratch.read("repo"), dirty);
    }

    #[test]
    fn a_detached_head_has_its_commit_and_no_branch() {
        let scratch = Scratch::new();
        let commit = scratch.repo("repo");
        scratch.run("repo", &["checkout", "-q", "--detach"]);
        assert_eq!(
            scratch.read("repo"),
            [head(&commit, None), GitPart::Dirty(false)]
        );
    }

    /// A linked worktree has its own branch and its own tree: a change in
    /// the main checkout leaves it clean.
    #[test]
    fn a_linked_worktree_has_its_own_branch_and_tree() {
        let scratch = Scratch::new();
        let commit = scratch.repo("repo");
        scratch.run(
            "repo",
            &["worktree", "add", "-q", "-b", "topic/wt", "../wt"],
        );
        fs::write(scratch.path("repo/file"), "two\n").unwrap();
        assert_eq!(
            scratch.read("wt"),
            [head(&commit, Some("topic/wt")), GitPart::Dirty(false)]
        );
        assert_eq!(
            scratch.read("repo"),
            [head(&commit, Some("main")), GitPart::Dirty(true)]
        );
    }

    /// A branch with no commit yet has nothing to record, nor has a folder
    /// outside any repository.
    #[test]
    fn an_unborn_branch_and_a_folder_outside_git_send_nothing() {
        let scratch = Scratch::new();
        fs::create_dir(scratch.path("unborn")).unwrap();
        scratch.run("unborn", &["init", "-q", "-b", "main"]);
        assert_eq!(scratch.read("unborn"), []);
        fs::create_dir(scratch.path("plain")).unwrap();
        assert_eq!(scratch.read("plain"), []);
    }

    /// A `GIT_DIR` or `GIT_WORK_TREE` from whatever ran the task, a git hook
    /// say, names another repository; the details are still those of the
    /// repository the task ran in.
    #[test]
    fn a_repository_named_by_the_environment_is_not_the_one_read() {
        let scratch = Scratch::new();
        let ours = scratch.repo("ours");
        scratch.repo("theirs");
        fs::write(scratch.path("theirs/file"), "two\n").unwrap();
        scratch.run("theirs", &["commit", "-q", "-am", "two"]);
        fs::write(scratch.path("theirs/file"), "three\n").unwrap();
        let clean = [head(&ours, Some("main")), GitPart::Dirty(false)];
        let theirs = ("GIT_DIR", scratch.path("theirs/.git").into());
        assert_eq!(scratch.read_with("ours", &[theirs]), clean);
        let split = [
            ("GIT_DIR", scratch.path("ours/.git").into()),
            ("GIT_WORK_TREE", scratch.path("theirs").into()),
        ];
        assert_eq!(scratch.read_with("ours", &split), clean);
    }

    /// Config the caller passes in the environment still applies: a
    /// repository git takes for another user's is read once `safe.directory`
    /// comes through `GIT_CONFIG_COUNT`. A git older than 2.36 ignores
    /// `GIT_TEST_ASSUME_DIFFERENT_OWNER`, so there the test has nothing to show.
    #[test]
    fn config_from_the_environment_still_applies() {
        let scratch = Scratch::new();
        let commit = scratch.repo("repo");
        let ignored = scratch
            .git()
            .current_dir(scratch.path("repo"))
            .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .status
            .success();
        if ignored {
            return;
        }
        let other_owner = ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1".into());
        assert_eq!(scratch.read_with("repo", &[other_owner.clone()]), []);
        let safe = [
            other_owner,
            ("GIT_CONFIG_COUNT", "1".into()),
            ("GIT_CONFIG_KEY_0", "safe.directory".into()),
            ("GIT_CONFIG_VALUE_0", "*".into()),
        ];
        assert_eq!(
            scratch.read_with("repo", &safe),
            [head(&commit, Some("main")), GitPart::Dirty(false)]
        );
    }

    /// A peek racing the end's read never loses the git details: run many
    /// times, each with peeks on another thread all through the end's read.
    #[test]
    fn a_peek_racing_the_end_never_loses_the_git_details() {
        let git = Git {
            commit: "abc123".into(),
            branch: Some("main".into()),
            dirty: None,
        };
        let record = TaskRecord {
            schema: SCHEMA,
            status: "running".into(),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        for i in 0..3000 {
            let (tx, rx) = mpsc::channel();
            let file =
                RecordFile::unsaved(&dir.path().join(i.to_string()), record.clone(), Some(rx));
            let start = Arc::new(std::sync::Barrier::new(3));
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let peek = {
                let (file, start, done) = (file.clone(), start.clone(), done.clone());
                std::thread::spawn(move || {
                    start.wait();
                    while !done.load(Ordering::SeqCst) {
                        file.peek_git();
                    }
                })
            };
            let send = {
                let (start, git) = (start.clone(), git.clone());
                std::thread::spawn(move || {
                    start.wait();
                    tx.send(GitPart::Head(git)).unwrap();
                })
            };
            start.wait();
            let read = file.git_details();
            done.store(true, Ordering::SeqCst);
            peek.join().unwrap();
            send.join().unwrap();
            assert_eq!(read, Some(git.clone()), "run {i}");
        }
    }

    /// A look at the git details while the task runs takes what has come and
    /// fixes nothing: whether the tree was dirty, coming after it, still
    /// reaches the record at the task's end.
    #[test]
    fn a_peek_at_the_git_details_leaves_the_rest_for_the_end() {
        let git = Git {
            commit: "abc123".into(),
            branch: Some("main".into()),
            dirty: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let record = TaskRecord {
            schema: SCHEMA,
            status: "running".into(),
            ..Default::default()
        };
        let file = RecordFile::begin_with(dir.path(), record, Some(rx)).unwrap();
        assert_eq!(file.peek_git(), None, "nothing yet, and no wait");
        tx.send(GitPart::Head(git.clone())).unwrap();
        assert_eq!(file.peek_git(), Some(git.clone()));
        tx.send(GitPart::Dirty(true)).unwrap();
        file.end(Duration::ZERO, Some(0), String::new(), String::new(), false);
        assert_eq!(
            read(file.path()).unwrap().git,
            Some(Git {
                dirty: Some(true),
                ..git
            })
        );
    }

    /// The task's end takes the commit and branch, and whether the tree was
    /// dirty only once that has come; with no commit by then, nothing.
    #[test]
    fn the_end_takes_the_git_details_that_have_come() {
        let git = Git {
            commit: "abc123".into(),
            branch: Some("main".into()),
            dirty: None,
        };
        let cases = [
            (
                vec![GitPart::Head(git.clone()), GitPart::Dirty(true)],
                Some(Some(true)),
            ),
            (vec![GitPart::Head(git.clone())], Some(None)),
            (vec![], None),
        ];
        for (sent, want) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (tx, rx) = mpsc::channel();
            for part in sent {
                tx.send(part).unwrap();
            }
            let record = TaskRecord {
                schema: SCHEMA,
                status: "running".into(),
                ..Default::default()
            };
            let file = RecordFile::begin_with(dir.path(), record, Some(rx)).unwrap();
            file.end(Duration::ZERO, Some(0), String::new(), String::new(), false);
            let want = want.map(|dirty| Git {
                dirty,
                ..git.clone()
            });
            assert_eq!(read(file.path()).unwrap().git, want);
            drop(tx);
        }
    }

    /// A build Bazel restarted in place lists both attempts in each index,
    /// oldest first; the summary is the last's, and so are its logs.
    #[test]
    fn a_restarted_builds_failures_get_the_last_attempts_logs() {
        let entry = tempfile::tempdir().unwrap();
        let folder = entry.path().join("bazel/1");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("actions.json"),
            serde_json::to_vec(&serde_json::json!({"actions": [
                {"label": "//a", "mnemonic": "Genrule", "success": false, "stderr": "actions/a/Genrule-1.stderr", "build_attempt": 1},
                {"label": "//a", "mnemonic": "Genrule", "success": false, "stderr": "actions/a/Genrule-2.stderr", "build_attempt": 2},
            ]}))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            folder.join("testlogs.json"),
            serde_json::to_vec(&serde_json::json!({"tests": [
                {"label": "//t", "run": 1, "shard": 1, "attempt": 1, "files": {"test.log": "testlogs/t/first"}},
                {"label": "//t", "run": 1, "shard": 1, "attempt": 1, "files": {"test.log": "testlogs/t/retry"}},
            ]}))
            .unwrap(),
        )
        .unwrap();
        let failure =
            |kind: &str, label: &str, detail: &str, attempt| bazel::bes::sink::summary::Failure {
                kind: kind.into(),
                label: label.into(),
                detail: detail.into(),
                attempt,
                logs: vec![],
                flaky: false,
                blocked_by: vec![],
            };
        let mut summary = Summary {
            failures: vec![
                failure("action", "//a", "Genrule", None),
                failure("test", "//t", "attempt 1", Some((1, 1, 1))),
            ],
            ..Default::default()
        };
        attach_logs(&mut summary, &folder);
        let logs: Vec<&Vec<String>> = summary.failures.iter().map(|f| &f.logs).collect();
        assert_eq!(
            logs,
            [
                &s(&["bazel/1/actions/a/Genrule-2.stderr"]),
                &s(&["bazel/1/testlogs/t/retry"]),
            ]
        );
    }

    /// A summary cut at its failure cap lists a key's first failures, so they
    /// get the first of its logs, not the last.
    #[test]
    fn a_cut_summarys_failures_get_their_own_logs() {
        let entry = tempfile::tempdir().unwrap();
        let folder = entry.path().join("bazel/1");
        fs::create_dir_all(&folder).unwrap();
        let actions: Vec<serde_json::Value> = (1..=3)
            .map(|n| serde_json::json!({"label": "//x", "mnemonic": "CppCompile", "success": false, "stderr": format!("actions/x/CppCompile-{n}.stderr"), "build_attempt": 1}))
            .collect();
        fs::write(
            folder.join("actions.json"),
            serde_json::to_vec(&serde_json::json!({ "actions": actions })).unwrap(),
        )
        .unwrap();
        let failure = || bazel::bes::sink::summary::Failure {
            kind: "action".into(),
            label: "//x".into(),
            detail: "CppCompile".into(),
            attempt: None,
            logs: vec![],
            flaky: false,
            blocked_by: vec![],
        };
        let mut summary = Summary {
            failures: vec![failure(), failure()],
            ..Default::default()
        };
        attach_logs(&mut summary, &folder);
        let logs: Vec<&Vec<String>> = summary.failures.iter().map(|f| &f.logs).collect();
        assert_eq!(
            logs,
            [
                &s(&["bazel/1/actions/x/CppCompile-1.stderr"]),
                &s(&["bazel/1/actions/x/CppCompile-2.stderr"]),
            ]
        );
    }

    /// The index's attempt count is the last attempt even when that attempt
    /// kept no failure of a key: the earlier attempt's log is not its.
    #[test]
    fn a_last_attempt_that_kept_nothing_gets_no_earlier_log() {
        let entry = tempfile::tempdir().unwrap();
        let folder = entry.path().join("bazel/1");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("actions.json"),
            serde_json::to_vec(&serde_json::json!({"build_attempts": 2, "actions": [
                {"label": "//a", "mnemonic": "Genrule", "success": false, "stderr": "actions/a/Genrule-1.stderr", "build_attempt": 1},
            ]}))
            .unwrap(),
        )
        .unwrap();
        let mut summary = Summary {
            failures: vec![bazel::bes::sink::summary::Failure {
                kind: "action".into(),
                label: "//a".into(),
                detail: "Genrule".into(),
                attempt: None,
                logs: vec![],
                flaky: false,
                blocked_by: vec![],
            }],
            ..Default::default()
        };
        attach_logs(&mut summary, &folder);
        assert!(
            summary.failures[0].logs.is_empty(),
            "{:?}",
            summary.failures[0].logs
        );
    }
}
