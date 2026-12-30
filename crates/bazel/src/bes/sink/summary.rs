//! What a build did, in brief, from its BES stream: the tallies of targets and
//! tests and the failures, for the task history's record of the run (see the
//! runtime's `task.json`).
//!
//! A target counts once per label, though Bazel can report one in several
//! configurations or under two ids. One that failed in loading or analysis
//! arrives as an `Aborted` payload under its own `TargetConfigured` or
//! `TargetCompleted` id (under a `ConfiguredLabel` or `UnconfiguredLabel` id
//! it names a root cause, a dependency, not a target asked for); any other
//! abort reason skips it. An aspect's completion is not a target. A flaky
//! test passed, its failed attempts marked `flaky`. A failure is a failed
//! action (Bazel reports every one), a test attempt that did not pass, or a
//! failed target neither explains; the first [`MAX_FAILURES`] are listed, the
//! rest counted, their labels kept (labels only), split as the list is into
//! failures of their own ([`Summary::unlisted_failed`]) and targets blocked
//! by others' failures ([`Summary::unlisted_blocked`]), so a count over
//! several builds takes each label once. A retry of the build in one stream
//! starts again at its `Started`, so the summary is the last attempt's.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::mpsc::RecvError;
use std::thread::{self, JoinHandle};

use axl_proto::build_event_stream::aborted::AbortReason;
use axl_proto::build_event_stream::build_event::Payload;
use axl_proto::build_event_stream::build_event_id::Id;
use axl_proto::build_event_stream::{BuildEvent, TestStatus};
use serde::{Deserialize, Serialize};

use crate::bes::BuildEventEnvelope;
use crate::fanout::{Subscriber, SubscriberFilter};

/// The most failures a summary lists.
pub const MAX_FAILURES: usize = 1000;

/// A listed failure's detail for target patterns that failed, as the run
/// view's heading names them (`failures.PATTERN_KIND`).
pub const PATTERN_DETAIL: &str = "target pattern";

/// A build's tallies and failures.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// Bazel's own id for the invocation (`BuildStarted.uuid`).
    pub invocation_id: String,
    pub targets_configured: u64,
    pub targets_built: u64,
    pub targets_failed: u64,
    pub targets_skipped: u64,
    pub tests_passed: u64,
    pub tests_flaky: u64,
    pub tests_failed: u64,
    /// Of `tests_failed`, the tests that failed to build: their targets are
    /// in `targets_failed` too, so a count of what failed takes each once.
    /// Set by [`Tally::finish`]; None in a summary an older CLI kept, which
    /// is how a reader tells one (`history_query.failure_pair`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_failed_to_build: Option<u64>,
    /// The targets whose failure is their own, as the failure summary's
    /// counts line counts them: each label with a failure of its own listed
    /// (or past the list) that is no test's and no target pattern's. A
    /// label that only failed loading (a missing package) counts where it
    /// is an entry; target patterns that failed are listed (their detail
    /// [`PATTERN_DETAIL`]) and counted apart
    /// ([`Summary::target_pattern_failures`]), as no target. Unlike
    /// `targets_failed`, a target blocked by another's failure never
    /// counts. None in an older CLI's summary, as `tests_failed_to_build`;
    /// an older CLI's counts a failed target pattern too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets_failed_own: Option<u64>,
    /// The failed target pattern entries, listed (or past the list): one
    /// per pattern event Bazel aborted, whose label joins the patterns it
    /// names, so an event naming several counts once: failures of their
    /// own that `targets_failed_own` leaves out, which a run's failure
    /// count takes in (`history_query.failure_pair`). None in an older
    /// CLI's summary, whose `targets_failed_own` counts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_pattern_failures: Option<u64>,
    /// The targets not built for another's failure (those with
    /// `blocked_by`, listed or not). None in an older CLI's summary, as
    /// `tests_failed_to_build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets_blocked: Option<u64>,
    pub failures: Vec<Failure>,
    /// Failures past [`MAX_FAILURES`], not listed.
    pub failures_not_listed: u64,
    /// The labels of the failures past the list that are their own (a
    /// flaky test's left out), each once, in order: labels only, so a run's
    /// count over its builds takes each label once however many failed
    /// past the list (`history_query.failure_pair`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlisted_failed: Vec<String>,
    /// The labels of the targets past the list blocked by others' failures,
    /// each once, in order, as [`Summary::unlisted_failed`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlisted_blocked: Vec<String>,
}

/// One failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    /// `action`, `test` or `target`.
    pub kind: String,
    pub label: String,
    /// An action's mnemonic; a test attempt's `attempt <n>`, after its shard
    /// and run when the test has more than one; [`PATTERN_DETAIL`] for
    /// target patterns that failed; empty for a target.
    pub detail: String,
    /// A test attempt's run, shard and attempt, to find its kept logs by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<(i32, i32, i32)>,
    /// Its logs the history kept, relative to the task's entry; filled in by
    /// the history once its indexes are written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
    /// A failed attempt of a test that passed on a later one (its summary
    /// `FLAKY`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flaky: bool,
    /// A target that did not build for others' failures, those root
    /// causes as Bazel names them (the first decides where the run's view
    /// lists it): drawn `○ … blocked by …`, not `✗`. Empty for any other.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
}

/// Whether an Aborted `reason` is a failure (analysis or loading), not a
/// skip or an interrupt.
fn failing(reason: i32) -> bool {
    matches!(
        AbortReason::try_from(reason),
        Ok(AbortReason::AnalysisFailure | AbortReason::LoadingFailure)
    )
}

/// The test statuses that are failures; `no_status`, `incomplete` and the
/// like are not.
const FAILED_TESTS: &[TestStatus] = &[
    TestStatus::Failed,
    TestStatus::Timeout,
    TestStatus::FailedToBuild,
    TestStatus::RemoteFailure,
    TestStatus::ToolHaltedBeforeTesting,
];

/// The events a summary is read from, for a filtered subscription.
pub fn filter() -> SubscriberFilter<Arc<BuildEventEnvelope>> {
    Arc::new(
        |envelope: &Arc<BuildEventEnvelope>| match envelope.event.payload.as_ref() {
            Some(
                Payload::Started(_)
                | Payload::Configured(_)
                | Payload::Completed(_)
                | Payload::Aborted(_)
                | Payload::Action(_)
                | Payload::TestResult(_)
                | Payload::TestSummary(_),
            ) => true,
            _ => false,
        },
    )
}

/// Read a summary from `recv` until the stream ends.
pub fn spawn(recv: Subscriber<Arc<BuildEventEnvelope>>) -> JoinHandle<Summary> {
    thread::spawn(move || {
        let mut tally = Tally::default();
        loop {
            match recv.recv() {
                Ok(envelope) => tally.event(&envelope.event),
                Err(RecvError) => break,
            }
        }
        tally.finish()
    })
}

/// A summary being read.
#[derive(Debug, Default)]
pub struct Tally {
    summary: Summary,
    /// Labels counted as built, failed or skipped.
    counted: HashSet<String>,
    /// Failed targets, in order (a test's summary looks its own up in
    /// them), and those a failure record already explains.
    failed_targets: indexmap::IndexSet<String>,
    explained: HashSet<String>,
    /// The tests that failed to build ([`Summary::tests_failed_to_build`]).
    tests_failed_to_build: u64,
    /// Whether the command tests (`test`, `coverage`), as its
    /// `BuildStarted` says: only then is a test target that failed to build
    /// a failed test.
    testing: bool,
    /// The test targets configured (a `_test rule` kind).
    test_targets: HashSet<String>,
    /// The test targets counted as failing to build, from their failed
    /// completion or their summary, each once.
    unbuilt_tests: HashSet<String>,
    /// The failed targets whose completion failed only for others'
    /// failures ([`blocked_by_others`]): a test among them is a blocked
    /// target, not a failed test, whatever its summary says.
    blocked: HashSet<String>,
    /// The labels of the failures pushed that count in `targets_failed_own`
    /// (target patterns' left out), and the target patterns'
    /// ([`Summary::target_pattern_failures`]).
    own_targets: HashSet<String>,
    own_patterns: HashSet<String>,
    /// The labels of the failures past the list that are their own and no
    /// test attempt's ([`Summary::unlisted_failed`]).
    unlisted_failed: indexmap::IndexSet<String>,
    /// The labels of the failed test attempts past the list, kept apart so
    /// a test that turns out flaky (its `TestSummary` says so later) is
    /// dropped, as its listed attempts are marked `flaky`.
    unlisted_tests: indexmap::IndexSet<String>,
    /// Each failed target's root causes, as Bazel names them (its failed
    /// completion's or Aborted configuration's children), in order.
    root_causes: indexmap::IndexMap<String, Vec<String>>,
    /// Targets whose failure is their own, by label, in order: a root cause
    /// that failed analysis or loading, or a target that failed with no
    /// action of its own (a missing source file).
    own_failures: indexmap::IndexMap<String, OwnFailure>,
}

/// Whether a failed `TargetCompleted` of `label` (`event`, `message` whether
/// its `failure_detail` says one) failed only for others' failures, as the
/// run's view decides it (`failure_records._blocked_by_others`): its root
/// causes name others alone, and one of them is a failed action (another
/// target's) or it says no failure of its own.
fn blocked_by_others(label: &str, event: &BuildEvent, message: bool) -> bool {
    let mut roots = vec![];
    let mut acted = false;
    for child in &event.children {
        match child.id.as_ref() {
            Some(Id::ActionCompleted(a)) => {
                roots.push(a.label.as_str());
                acted |= !a.primary_output.is_empty();
            }
            Some(Id::ConfiguredLabel(c)) => roots.push(c.label.as_str()),
            Some(Id::UnconfiguredLabel(u)) => roots.push(u.label.as_str()),
            _ => {}
        }
    }
    if roots.is_empty() || roots.contains(&label) {
        return false;
    }
    acted || !message
}

/// What made a target's failure its own ([`Tally::own_failures`]).
#[derive(Debug, Clone, Copy, PartialEq)]
enum OwnFailure {
    /// A target that failed analysis (an Aborted `configured_label`, or a
    /// target's own with a description), or failed with no action of its
    /// own.
    Target,
    /// It failed loading (an Aborted `unconfigured_label`): an entry only
    /// where a target naming it is not one itself ([`Tally::finish`]).
    Loading,
    /// A target pattern that failed loading.
    Pattern,
}

impl Tally {
    /// Take one event.
    pub fn event(&mut self, event: &BuildEvent) {
        let id = event.id.as_ref().and_then(|id| id.id.as_ref());
        match (event.payload.as_ref(), id) {
            (Some(Payload::Started(started)), _) => {
                *self = Tally::default();
                self.summary.invocation_id = started.uuid.clone();
                self.testing = matches!(started.command.as_str(), "test" | "coverage");
            }
            (Some(Payload::Aborted(aborted)), Some(Id::TargetConfigured(id)))
                if id.aspect.is_empty() =>
            {
                self.aborted(&id.label, aborted.reason);
                if failing(aborted.reason) {
                    if !aborted.description.is_empty() {
                        self.note_own(&id.label, OwnFailure::Target);
                    }
                    self.note_root_causes(&id.label, event);
                }
            }
            (Some(Payload::Aborted(aborted)), Some(Id::TargetCompleted(id)))
                if id.aspect.is_empty() =>
            {
                self.aborted(&id.label, aborted.reason);
                if failing(aborted.reason) && !aborted.description.is_empty() {
                    self.note_own(&id.label, OwnFailure::Target);
                }
            }
            // A root cause that failed analysis, not asked for itself: a
            // failed target, and a failure of its own.
            (Some(Payload::Aborted(aborted)), Some(Id::ConfiguredLabel(id)))
                if failing(aborted.reason) && !id.label.is_empty() =>
            {
                self.aborted(&id.label, aborted.reason);
                self.note_own(&id.label, OwnFailure::Target);
            }
            // One that failed loading (its package broken, a source file
            // missing): no target, but a root cause all the same.
            (Some(Payload::Aborted(_)), Some(Id::UnconfiguredLabel(id)))
                if !id.label.is_empty() =>
            {
                self.note_own(&id.label, OwnFailure::Loading);
            }
            (Some(Payload::Aborted(aborted)), Some(Id::Pattern(id)))
                if failing(aborted.reason) && !aborted.description.is_empty() =>
            {
                self.note_own(&id.pattern.join(" "), OwnFailure::Pattern);
            }
            (Some(Payload::Configured(configured)), Some(Id::TargetConfigured(id)))
                if id.aspect.is_empty() =>
            {
                self.summary.targets_configured += 1;
                if configured.target_kind.ends_with("_test rule") {
                    self.test_targets.insert(id.label.clone());
                }
            }
            (Some(Payload::Completed(target)), Some(Id::TargetCompleted(id)))
                if id.aspect.is_empty() =>
            {
                if !self.counted.insert(id.label.clone()) {
                    return;
                }
                if target.success {
                    self.summary.targets_built += 1;
                } else {
                    self.summary.targets_failed += 1;
                    self.failed_targets.insert(id.label.clone());
                    let has_own_action = self.note_root_causes(&id.label, event);
                    let message = target
                        .failure_detail
                        .as_ref()
                        .is_some_and(|d| !d.message.is_empty());
                    if message && !has_own_action {
                        // A missing source file: its failure is its own.
                        self.note_own(&id.label, OwnFailure::Target);
                    }
                    // A test that failed to build itself, which Bazel posts
                    // no summary for, is a failed test too, as Bazel counts
                    // it and the run's view does; one blocked by another's
                    // failure is a blocked target alone.
                    if blocked_by_others(&id.label, event, message) {
                        self.blocked.insert(id.label.clone());
                    } else if self.testing
                        && self.test_targets.contains(&id.label)
                        && self.unbuilt_tests.insert(id.label.clone())
                    {
                        self.summary.tests_failed += 1;
                        self.tests_failed_to_build += 1;
                    }
                }
            }
            (Some(Payload::TestSummary(summary)), Some(Id::TestSummary(_))) => {
                match TestStatus::try_from(summary.overall_status) {
                    Ok(TestStatus::Passed) => self.summary.tests_passed += 1,
                    Ok(TestStatus::Flaky) => {
                        self.summary.tests_passed += 1;
                        self.summary.tests_flaky += 1;
                        let label = event.id.as_ref().and_then(|id| match &id.id {
                            Some(Id::TestSummary(id)) => Some(id.label.as_str()),
                            _ => None,
                        });
                        for f in &mut self.summary.failures {
                            if f.kind == "test" && Some(f.label.as_str()) == label {
                                f.flaky = true;
                            }
                        }
                        if let Some(label) = label {
                            self.unlisted_tests.shift_remove(label);
                        }
                    }
                    Ok(status) if FAILED_TESTS.contains(&status) => {
                        let label = event.id.as_ref().and_then(|id| match &id.id {
                            Some(Id::TestSummary(id)) => Some(id.label.clone()),
                            _ => None,
                        });
                        // Its target is a failed target too: by its status,
                        // not its label, which another configuration's
                        // failed target may share; one its failed
                        // completion counted already is not counted again,
                        // and one its completion found blocked by another's
                        // failure is no failed test (Bazel counts it one).
                        if status == TestStatus::FailedToBuild {
                            if label.is_some_and(|l| {
                                self.blocked.contains(&l) || !self.unbuilt_tests.insert(l)
                            }) {
                                return;
                            }
                            self.tests_failed_to_build += 1;
                        }
                        self.summary.tests_failed += 1;
                    }
                    _ => {}
                }
            }
            (Some(Payload::Action(action)), Some(Id::ActionCompleted(id))) if !action.success => {
                let detail = if action.r#type.is_empty() {
                    "Action".to_string()
                } else {
                    action.r#type.clone()
                };
                self.fail("action", &id.label, detail, None);
            }
            (Some(Payload::TestResult(result)), Some(Id::TestResult(id))) => {
                let failed = TestStatus::try_from(result.status)
                    .is_ok_and(|status| FAILED_TESTS.contains(&status));
                if failed {
                    let detail = format!("attempt {}", id.attempt);
                    self.fail(
                        "test",
                        &id.label,
                        detail,
                        Some((id.run, id.shard, id.attempt)),
                    );
                }
            }
            _ => {}
        }
    }

    /// Keep `label`'s root causes as Bazel names them (`event`'s children:
    /// a failed action's label, or a configured or unconfigured label), as
    /// the run's view reads them (`failure_records.note_blocked`): each
    /// once, the target itself among them only where it is the one, or
    /// named by another than its own action. Whether one of them is an
    /// action (an output of its own).
    fn note_root_causes(&mut self, label: &str, event: &BuildEvent) -> bool {
        let mut roots: Vec<String> = vec![];
        let mut has_own_action = false;
        for child in &event.children {
            let (root, action) = match child.id.as_ref() {
                Some(Id::ActionCompleted(a)) => (a.label.as_str(), !a.primary_output.is_empty()),
                Some(Id::ConfiguredLabel(c)) => (c.label.as_str(), false),
                Some(Id::UnconfiguredLabel(u)) => (u.label.as_str(), false),
                _ => continue,
            };
            has_own_action |= action;
            if !root.is_empty() && !roots.iter().any(|r| r == root) && (root != label || !action) {
                roots.push(root.to_owned());
            }
        }
        let alone = roots.len() == 1;
        roots.retain(|r| r != label || alone);
        if !label.is_empty() && !roots.is_empty() {
            self.root_causes.insert(label.to_owned(), roots);
        }
        has_own_action
    }

    /// Note `label`'s failure as its own ([`OwnFailure`]), once.
    fn note_own(&mut self, label: &str, kind: OwnFailure) {
        if !label.is_empty() && !self.own_failures.contains_key(label) {
            self.own_failures.insert(label.to_owned(), kind);
        }
    }

    /// A target that did not build: failed when its loading or analysis did,
    /// else skipped; once per label.
    fn aborted(&mut self, label: &str, reason: i32) {
        if label.is_empty() || !self.counted.insert(label.to_owned()) {
            return;
        }
        match AbortReason::try_from(reason) {
            Ok(AbortReason::AnalysisFailure | AbortReason::LoadingFailure) => {
                self.summary.targets_failed += 1;
                self.failed_targets.insert(label.to_owned());
            }
            _ => self.summary.targets_skipped += 1,
        }
    }

    fn fail(&mut self, kind: &str, label: &str, detail: String, attempt: Option<(i32, i32, i32)>) {
        self.explained.insert(label.to_owned());
        self.push(Failure {
            kind: kind.to_owned(),
            label: label.to_owned(),
            detail,
            attempt,
            logs: vec![],
            flaky: false,
            blocked_by: vec![],
        });
    }

    /// List `failure`, its labels as Bazel meant them where its events
    /// spelled them in Latin-1 ([`crate::bes::repaired`]).
    fn push(&mut self, mut failure: Failure) {
        let repair = |s: &mut String| {
            if let Some(fixed) = crate::bes::repaired(s) {
                *s = fixed;
            }
        };
        let pattern = failure.kind == "target"
            && self.own_failures.get(&failure.label) == Some(&OwnFailure::Pattern);
        repair(&mut failure.label);
        failure.blocked_by.iter_mut().for_each(repair);
        if pattern {
            self.own_patterns.insert(failure.label.clone());
        } else if failure.kind != "test" && failure.blocked_by.is_empty() {
            self.own_targets.insert(failure.label.clone());
        }
        if self.summary.failures.len() < MAX_FAILURES {
            self.summary.failures.push(failure);
        } else {
            self.summary.failures_not_listed += 1;
            if !failure.blocked_by.is_empty() {
                // Each blocked target is pushed once ([`Tally::finish`]).
                self.summary.unlisted_blocked.push(failure.label);
            } else if failure.kind == "test" {
                self.unlisted_tests.insert(failure.label);
            } else {
                self.unlisted_failed.insert(failure.label);
            }
        }
    }

    /// The summary: after the failed actions and tests, the targets, by
    /// the run view's rule (`failures.failure_entries`): those whose
    /// failure is their own (a root cause that failed analysis, a target
    /// with no action of its own, one that failed loading where a target
    /// naming it is not an entry itself, target patterns that failed, their
    /// detail [`PATTERN_DETAIL`]); then the failed targets none of
    /// those is about and no root cause blocks; then those blocked by
    /// others' failures (`blocked_by`). And a test attempt's detail naming
    /// its shard and run where the test has more than one.
    pub fn finish(mut self) -> Summary {
        let mut own: HashSet<String> = self.explained.clone();
        for (label, kind) in &self.own_failures {
            if *kind != OwnFailure::Loading {
                own.insert(label.clone());
            }
        }
        let mut referrers: std::collections::HashMap<&str, Vec<&str>> = Default::default();
        for (label, roots) in &self.root_causes {
            for root in roots {
                referrers
                    .entry(root.as_str())
                    .or_default()
                    .push(label.as_str());
            }
        }
        let mut entries: Vec<String> = vec![];
        for (label, kind) in &self.own_failures {
            let entry = match kind {
                OwnFailure::Loading => referrers
                    .get(label.as_str())
                    .is_none_or(|names| names.iter().any(|n| !own.contains(*n) || *n == label)),
                _ => true,
            };
            if entry {
                entries.push(label.clone());
            }
        }
        own.extend(entries.iter().cloned());
        let blocked: Vec<(String, Vec<String>)> = self
            .root_causes
            .iter()
            .filter(|(label, _)| !own.contains(*label))
            .filter_map(|(label, roots)| {
                let others: Vec<String> = roots.iter().filter(|r| *r != label).cloned().collect();
                (!others.is_empty()).then(|| (label.clone(), others))
            })
            .collect();
        let patterns: HashSet<String> = self
            .own_failures
            .iter()
            .filter(|(_, kind)| **kind == OwnFailure::Pattern)
            .map(|(label, _)| label.clone())
            .collect();
        let target = |label: String, blocked_by: Vec<String>| Failure {
            kind: "target".to_owned(),
            detail: if patterns.contains(&label) {
                PATTERN_DETAIL.to_owned()
            } else {
                String::new()
            },
            label,
            attempt: None,
            logs: vec![],
            flaky: false,
            blocked_by,
        };
        let entries: Vec<String> = entries
            .into_iter()
            .filter(|l| !self.explained.contains(l))
            .collect();
        for label in entries {
            self.push(target(label, vec![]));
        }
        for label in std::mem::take(&mut self.failed_targets) {
            if !own.contains(&label) && !blocked.iter().any(|(b, _)| *b == label) {
                self.push(target(label, vec![]));
            }
        }
        self.summary.targets_blocked = Some(blocked.len() as u64);
        for (label, roots) in blocked {
            self.push(target(label, roots));
        }
        self.summary.targets_failed_own = Some(self.own_targets.len() as u64);
        self.summary.target_pattern_failures = Some(self.own_patterns.len() as u64);
        let mut unlisted = std::mem::take(&mut self.unlisted_failed);
        unlisted.extend(std::mem::take(&mut self.unlisted_tests));
        self.summary.unlisted_failed = unlisted.into_iter().collect();
        self.summary.tests_failed_to_build = Some(self.tests_failed_to_build);
        let mut spread: std::collections::HashMap<&str, (i32, i32)> = Default::default();
        for f in &self.summary.failures {
            if let Some((run, shard, _)) = f.attempt {
                let s = spread.entry(f.label.as_str()).or_insert((1, 1));
                *s = (s.0.max(run), s.1.max(shard));
            }
        }
        let spread: std::collections::HashMap<String, (i32, i32)> =
            spread.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        for f in &mut self.summary.failures {
            if let Some((run, shard, attempt)) = f.attempt {
                let (runs, shards) = spread[&f.label];
                let mut parts = vec![];
                if shards > 1 {
                    parts.push(format!("shard {shard}"));
                }
                if runs > 1 {
                    parts.push(format!("run {run}"));
                }
                parts.push(format!("attempt {attempt}"));
                f.detail = parts.join(" · ");
            }
        }
        self.summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axl_proto::build_event_stream::build_event_id::{
        ActionCompletedId, BuildStartedId, PatternExpandedId, TargetCompletedId,
        TargetConfiguredId, TestResultId, TestSummaryId,
    };
    use axl_proto::build_event_stream::{
        Aborted, ActionExecuted, BuildEventId, BuildStarted, TargetComplete, TargetConfigured,
        TestResult, TestSummary,
    };

    fn ev(id: Id, payload: Payload) -> BuildEvent {
        BuildEvent {
            id: Some(BuildEventId { id: Some(id) }),
            payload: Some(payload),
            ..Default::default()
        }
    }

    fn configured(label: &str, aspect: &str) -> BuildEvent {
        ev(
            Id::TargetConfigured(TargetConfiguredId {
                label: label.into(),
                aspect: aspect.into(),
            }),
            Payload::Configured(TargetConfigured::default()),
        )
    }

    /// `label` configured as a test target.
    fn test_target(label: &str) -> BuildEvent {
        ev(
            Id::TargetConfigured(TargetConfiguredId {
                label: label.into(),
                aspect: String::new(),
            }),
            Payload::Configured(TargetConfigured {
                target_kind: "sh_test rule".into(),
                ..Default::default()
            }),
        )
    }

    fn completed(label: &str, aspect: &str, success: bool) -> BuildEvent {
        ev(
            Id::TargetCompleted(TargetCompletedId {
                label: label.into(),
                aspect: aspect.into(),
                ..Default::default()
            }),
            Payload::Completed(TargetComplete {
                success,
                ..Default::default()
            }),
        )
    }

    fn aborted(label: &str, reason: AbortReason) -> BuildEvent {
        ev(
            Id::TargetConfigured(TargetConfiguredId {
                label: label.into(),
                aspect: String::new(),
            }),
            Payload::Aborted(Aborted {
                reason: reason as i32,
                ..Default::default()
            }),
        )
    }

    fn action(label: &str, mnemonic: &str, success: bool) -> BuildEvent {
        ev(
            Id::ActionCompleted(ActionCompletedId {
                label: label.into(),
                ..Default::default()
            }),
            Payload::Action(ActionExecuted {
                success,
                r#type: mnemonic.into(),
                ..Default::default()
            }),
        )
    }

    fn test_result(
        label: &str,
        run: i32,
        shard: i32,
        attempt: i32,
        status: TestStatus,
    ) -> BuildEvent {
        ev(
            Id::TestResult(TestResultId {
                label: label.into(),
                run,
                shard,
                attempt,
                ..Default::default()
            }),
            Payload::TestResult(TestResult {
                status: status as i32,
                ..Default::default()
            }),
        )
    }

    fn test_summary(label: &str, status: TestStatus) -> BuildEvent {
        ev(
            Id::TestSummary(TestSummaryId {
                label: label.into(),
                ..Default::default()
            }),
            Payload::TestSummary(TestSummary {
                overall_status: status as i32,
                ..Default::default()
            }),
        )
    }

    fn summarize(events: &[BuildEvent]) -> Summary {
        let mut tally = Tally::default();
        for e in events {
            tally.event(e);
        }
        tally.finish()
    }

    #[test]
    fn targets_and_tests_are_counted_once_each() {
        let s = summarize(&[
            ev(
                Id::Started(BuildStartedId {}),
                Payload::Started(BuildStarted {
                    uuid: "u-1".into(),
                    ..Default::default()
                }),
            ),
            configured("//a:a", ""),
            configured("//a:a", "//x.bzl%y"),
            completed("//a:a", "", true),
            completed("//a:a", "", true),
            completed("//a:a", "//x.bzl%y", false),
            completed("//b:b", "", false),
            aborted("//c:c", AbortReason::Skipped),
            aborted("//d:d", AbortReason::AnalysisFailure),
            aborted("//d:d", AbortReason::AnalysisFailure),
            test_summary("//t:pass", TestStatus::Passed),
            test_summary("//t:flaky", TestStatus::Flaky),
            test_summary("//t:fail", TestStatus::Failed),
            test_summary("//t:none", TestStatus::NoStatus),
        ]);
        assert_eq!(s.invocation_id, "u-1");
        assert_eq!(
            (
                s.targets_configured,
                s.targets_built,
                s.targets_failed,
                s.targets_skipped
            ),
            (1, 1, 2, 1)
        );
        assert_eq!((s.tests_passed, s.tests_flaky, s.tests_failed), (2, 1, 1));
        let failed: Vec<(&str, &str)> = s
            .failures
            .iter()
            .map(|f| (f.kind.as_str(), f.label.as_str()))
            .collect();
        assert_eq!(failed, [("target", "//b:b"), ("target", "//d:d")]);
    }

    /// A failed target whose root causes are other targets (Bazel's
    /// children of its completion) is listed blocked; one whose own action
    /// failed is explained by that failure; one with no cause named, plain.
    #[test]
    fn a_target_blocked_by_another_is_marked_so() {
        let with_causes = |label: &str, causes: &[&str]| {
            let mut e = completed(label, "", false);
            e.children = causes
                .iter()
                .map(|c| BuildEventId {
                    id: Some(Id::ActionCompleted(ActionCompletedId {
                        label: (*c).into(),
                        primary_output: format!("bazel-out/{c}.out"),
                        ..Default::default()
                    })),
                })
                .collect();
            e
        };
        let s = summarize(&[
            with_causes("//app:bin", &["//lib:broken"]),
            with_causes("//lib:broken", &["//lib:broken"]),
            action("//lib:broken", "Genrule", false),
            with_causes("//app:missing", &[]),
        ]);
        let shown: Vec<(&str, &str, Vec<&str>)> = s
            .failures
            .iter()
            .map(|f| {
                (
                    f.kind.as_str(),
                    f.label.as_str(),
                    f.blocked_by.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("action", "//lib:broken", vec![]),
                ("target", "//app:missing", vec![]),
                ("target", "//app:bin", vec!["//lib:broken"]),
            ]
        );
    }

    /// Target patterns that failed to load are listed, their detail
    /// [`PATTERN_DETAIL`], but are no target: `targets_failed_own` counts
    /// the target that failed analysis alone, as the failure summary's
    /// counts line does. A pattern given as a label (`//nope:x`) is still
    /// a pattern; one Aborted with no description is no failure.
    #[test]
    fn a_failed_target_pattern_is_listed_but_is_no_target() {
        let pattern = |patterns: &[&str], description: &str| {
            ev(
                Id::Pattern(PatternExpandedId {
                    pattern: patterns.iter().map(|p| (*p).into()).collect(),
                }),
                Payload::Aborted(Aborted {
                    reason: AbortReason::LoadingFailure as i32,
                    description: description.into(),
                }),
            )
        };
        let mut broken = aborted("//a:b", AbortReason::AnalysisFailure);
        if let Some(Payload::Aborted(a)) = broken.payload.as_mut() {
            a.description = "error in rule".into();
        }
        let s = summarize(&[
            pattern(&["//nope:x"], "no such package 'nope'"),
            pattern(&["//lm:all", "//lm2:all"], "while parsing '//lm:all'"),
            pattern(&["//quiet:all"], ""),
            broken,
        ]);
        let shown: Vec<(&str, &str, &str)> = s
            .failures
            .iter()
            .map(|f| (f.kind.as_str(), f.label.as_str(), f.detail.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("target", "//nope:x", PATTERN_DETAIL),
                ("target", "//lm:all //lm2:all", PATTERN_DETAIL),
                ("target", "//a:b", ""),
            ]
        );
        assert_eq!(
            (
                s.targets_failed,
                s.targets_failed_own,
                s.target_pattern_failures
            ),
            (1, Some(1), Some(2))
        );
    }

    /// Over every Bazel 7.7.3, 8.9.0 and 9.3.3 recording in the failure
    /// fixtures, a summary
    /// splits the failures as the run's Failures tab lists them (its
    /// golden): the same labels failed (`✗`, an entry of their own),
    /// target patterns among them ([`PATTERN_DETAIL`]), and blocked (`○`,
    /// by the same root causes), and counts its targets as its counts line
    /// does. The recap a record keeps and the view a live run shows agree.
    #[test]
    fn the_summary_splits_failures_as_the_failures_tab_does() {
        // From Bazel's runfiles root, or from this crate's folder (cargo).
        let fixtures = [
            std::path::PathBuf::from("crates/aspect-cli/tests/testdata/failures"),
            std::path::PathBuf::from("../aspect-cli/tests/testdata/failures"),
        ]
        .into_iter()
        .find(|p| p.is_dir())
        .expect("the failure fixtures");
        let mut checked = 0;
        let mut wrong = vec![];
        let mut cases: Vec<_> = std::fs::read_dir(&fixtures)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        cases.sort();
        for case in cases {
            let Ok(files) = std::fs::read_dir(&case) else {
                continue;
            };
            let mut names: Vec<String> = files
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                .filter(|n| {
                    ["7.7.3.", "8.9.0.", "9.3.3."]
                        .iter()
                        .any(|v| n.starts_with(v))
                        && n.ends_with(".bep.json")
                })
                .collect();
            names.sort();
            for name in names {
                let prefix = name.trim_end_matches(".bep.json");
                let Ok(golden) = std::fs::read_to_string(case.join(format!("{prefix}.golden")))
                else {
                    continue;
                };
                let mut tally = Tally::default();
                for line in std::fs::read_to_string(case.join(&name)).unwrap().lines() {
                    if let Ok(event) = crate::bes::stored::from_json(line) {
                        tally.event(&event);
                    }
                }
                let summary = tally.finish();
                // A flaky test's failed attempts are no failure the tab
                // lists (nor the recap: `history_query.failure_list`).
                let mut failed: Vec<String> = summary
                    .failures
                    .iter()
                    .filter(|f| f.blocked_by.is_empty() && !f.flaky)
                    .map(|f| f.label.clone())
                    .collect();
                let mut blocked: Vec<String> = summary
                    .failures
                    .iter()
                    .filter(|f| !f.blocked_by.is_empty())
                    .map(|f| format!("{}  blocked by {}", f.label, f.blocked_by[0]))
                    .collect();
                failed.sort();
                failed.dedup();
                blocked.sort();
                let tab = golden
                    .split("--- Failures tab\n")
                    .nth(1)
                    .unwrap_or_default();
                let mut want_failed: Vec<String> = vec![];
                let mut want_blocked: Vec<String> = vec![];
                let mut want_patterns: Vec<String> = vec![];
                for row in tab.lines() {
                    if let Some(rest) = row.strip_prefix("✗ ") {
                        // `✗ //a:b  …`, or `✗ //a:b · <BUILD line>  …` for a
                        // target with no record of its own.
                        let mut fields = rest.split("  ");
                        let label = fields
                            .next()
                            .unwrap_or_default()
                            .split(" · ")
                            .next()
                            .unwrap_or_default();
                        if label.starts_with("//") || label.starts_with('@') {
                            want_failed.push(label.to_owned());
                        }
                        if fields.next() == Some(PATTERN_DETAIL) {
                            want_patterns.push(label.to_owned());
                        }
                    } else if let Some(rest) = row.strip_prefix("○ ") {
                        // `○ //a:b  blocked by //c:d` (or `:d` in its package,
                        // `and N more`): the label and its first root.
                        let (label, by) = rest.split_once("  blocked by ").unwrap_or((rest, ""));
                        let by = by.split(" and ").next().unwrap_or_default();
                        let pkg = label.rsplit_once(':').map(|(p, _)| p).unwrap_or("");
                        let root = if by.starts_with(':') {
                            format!("{pkg}{by}")
                        } else {
                            by.to_owned()
                        };
                        want_blocked.push(format!("{label}  blocked by {root}"));
                    }
                }
                want_failed.sort();
                want_failed.dedup();
                want_blocked.sort();
                // The failure summary's targets (`N built, N failed, N
                // blocked · …`): those that failed themselves, and blocked.
                let line = golden
                    .lines()
                    .find(|l| l.contains(" built, ") && l.contains(" passed"))
                    .unwrap_or_default();
                let targets = line
                    .split(" · ")
                    .find(|p| p.contains(" built, "))
                    .unwrap_or("");
                let count = |word: &str| -> u64 {
                    targets
                        .split(", ")
                        .find_map(|p| p.strip_suffix(word))
                        .and_then(|n| n.trim().rsplit(' ').next())
                        .and_then(|n| n.replace(',', "").parse().ok())
                        .unwrap_or(0)
                };
                let counted = (
                    summary.targets_failed_own.unwrap_or_default(),
                    summary.targets_blocked.unwrap_or_default(),
                );
                // Its tests (`N tests passed, N failed`), as the run's view
                // counts them live: a blocked test target is no failed test.
                let tests = line
                    .split(" · ")
                    .find(|p| p.contains(" passed"))
                    .unwrap_or("");
                let tests_failed: u64 = tests
                    .split(", ")
                    .find_map(|p| p.strip_suffix(" failed"))
                    .and_then(|n| n.trim().rsplit(' ').next())
                    .and_then(|n| n.replace(',', "").parse().ok())
                    .unwrap_or(0);
                if !line.is_empty() && summary.tests_failed != tests_failed {
                    wrong.push(format!(
                        "{}/{prefix}: summary tests failed {}, the failure summary's {line:?}",
                        case.file_name().unwrap().to_string_lossy(),
                        summary.tests_failed
                    ));
                }
                if !line.is_empty() && counted != (count(" failed"), count(" blocked")) {
                    wrong.push(format!(
                        "{}/{prefix}: summary counts {counted:?}, the failure summary's {line:?}",
                        case.file_name().unwrap().to_string_lossy()
                    ));
                }
                checked += 1;
                if (&failed, &blocked) != (&want_failed, &want_blocked) {
                    wrong.push(format!(
                        "{}/{prefix}:\n  summary ✗ {failed:?} ○ {blocked:?}\n  tab     ✗ {want_failed:?} ○ {want_blocked:?}",
                        case.file_name().unwrap().to_string_lossy()
                    ));
                }
                let patterns: Vec<&str> = summary
                    .failures
                    .iter()
                    .filter(|f| f.detail == PATTERN_DETAIL)
                    .map(|f| f.label.as_str())
                    .collect();
                if patterns != want_patterns
                    || summary.target_pattern_failures != Some(want_patterns.len() as u64)
                {
                    wrong.push(format!(
                        "{}/{prefix}: summary target patterns {patterns:?} ({:?} counted), the tab's {want_patterns:?}",
                        case.file_name().unwrap().to_string_lossy(),
                        summary.target_pattern_failures
                    ));
                }
            }
        }
        assert!(checked > 40, "only {checked} recordings read");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A test target that fails to build is a failed target and, where
    /// Bazel posts its summary `FAILED_TO_BUILD`, a failed test too: noted
    /// (`tests_failed_to_build`) so a count of what failed takes it once. One
    /// whose summary is Aborted is a failed target alone.
    #[test]
    fn a_test_that_fails_to_build_is_noted_as_its_target_too() {
        let testing = || {
            ev(
                Id::Started(BuildStartedId {}),
                Payload::Started(BuildStarted {
                    command: "test".into(),
                    ..Default::default()
                }),
            )
        };
        let s = summarize(&[
            testing(),
            test_target("//t:unbuilt"),
            completed("//t:unbuilt", "", false),
            test_summary("//t:unbuilt", TestStatus::FailedToBuild),
            test_summary("//t:fail", TestStatus::Failed),
        ]);
        assert_eq!(
            (
                s.targets_failed,
                s.tests_failed,
                s.tests_failed_to_build.unwrap_or_default()
            ),
            (1, 2, 1)
        );
        let s = summarize(&[completed("//t:unbuilt", "", false)]);
        assert_eq!(
            (
                s.targets_failed,
                s.tests_failed,
                s.tests_failed_to_build.unwrap_or_default()
            ),
            (1, 0, 0)
        );
        // One its completion counted already, its own failure, is not
        // counted again for its summary.
        let s = summarize(&[
            testing(),
            test_target("//t:unbuilt"),
            completed("//t:unbuilt", "", false),
            test_summary("//t:unbuilt", TestStatus::FailedToBuild),
        ]);
        assert_eq!(
            (s.tests_failed, s.tests_failed_to_build.unwrap_or_default()),
            (1, 1)
        );
        // One blocked by another's failure is a blocked target, not a
        // failed test, though Bazel's summary says it failed to build.
        let mut blocked = completed("//t:blocked", "", false);
        blocked.children = vec![BuildEventId {
            id: Some(Id::ActionCompleted(ActionCompletedId {
                label: "//lib:broken".into(),
                primary_output: "bazel-out/broken.out".into(),
                ..Default::default()
            })),
        }];
        let s = summarize(&[
            testing(),
            test_target("//t:blocked"),
            blocked,
            test_summary("//t:blocked", TestStatus::FailedToBuild),
        ]);
        assert_eq!(
            (
                s.targets_blocked.unwrap_or_default(),
                s.tests_failed,
                s.tests_failed_to_build.unwrap_or_default()
            ),
            (1, 0, 0)
        );
        // A test that ran and failed is no test that failed to build, though
        // its label failed to build in another configuration.
        let s = summarize(&[
            completed("//t:both", "", false),
            test_summary("//t:both", TestStatus::Failed),
        ]);
        assert_eq!(
            (
                s.targets_failed,
                s.tests_failed,
                s.tests_failed_to_build.unwrap_or_default()
            ),
            (1, 1, 0)
        );
    }

    #[test]
    fn failures_are_actions_and_attempts_then_unexplained_targets() {
        let s = summarize(&[
            action("//a:a", "CppCompile", false),
            action("//a:a", "CppCompile", true),
            action("//g:g", "", false),
            completed("//a:a", "", false),
            completed("//b:b", "", false),
            test_result("//t:t", 1, 1, 1, TestStatus::Failed),
            test_result("//t:t", 1, 2, 1, TestStatus::Passed),
            test_result("//t:t", 1, 2, 2, TestStatus::Timeout),
            test_result("//u:u", 1, 1, 1, TestStatus::Flaky),
        ]);
        let got: Vec<(&str, &str, &str)> = s
            .failures
            .iter()
            .map(|f| (f.kind.as_str(), f.label.as_str(), f.detail.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("action", "//a:a", "CppCompile"),
                ("action", "//g:g", "Action"),
                ("test", "//t:t", "shard 1 · attempt 1"),
                ("test", "//t:t", "shard 2 · attempt 2"),
                ("target", "//b:b", ""),
            ]
        );
        assert_eq!(s.failures[2].attempt, Some((1, 1, 1)));
    }

    /// A test whose summary is flaky marks its failed attempts so, and no
    /// other test's.
    #[test]
    fn a_flaky_tests_failed_attempts_are_marked() {
        let s = summarize(&[
            test_result("//t:flaky", 1, 1, 1, TestStatus::Failed),
            test_result("//t:fail", 1, 1, 1, TestStatus::Failed),
            test_result("//t:flaky", 1, 1, 2, TestStatus::Passed),
            test_summary("//t:flaky", TestStatus::Flaky),
            test_summary("//t:fail", TestStatus::Failed),
        ]);
        let got: Vec<(&str, bool)> = s
            .failures
            .iter()
            .map(|f| (f.label.as_str(), f.flaky))
            .collect();
        assert_eq!(got, [("//t:flaky", true), ("//t:fail", false)]);
    }

    #[test]
    fn a_retry_in_the_stream_starts_again() {
        let started = ev(
            Id::Started(BuildStartedId {}),
            Payload::Started(BuildStarted {
                uuid: "second".into(),
                ..Default::default()
            }),
        );
        let s = summarize(&[
            completed("//b:b", "", false),
            started,
            completed("//a:a", "", true),
        ]);
        assert_eq!(
            (s.invocation_id.as_str(), s.targets_built, s.targets_failed),
            ("second", 1, 0)
        );
        assert!(s.failures.is_empty());
    }

    #[test]
    fn failures_past_the_cap_are_counted() {
        let events: Vec<_> = (0..MAX_FAILURES + 5)
            .map(|i| action(&format!("//p:{i}"), "Genrule", false))
            .collect();
        let s = summarize(&events);
        assert_eq!((s.failures.len(), s.failures_not_listed), (MAX_FAILURES, 5));
        // Their labels kept, each once, so a count over builds takes each
        // once.
        let unlisted: Vec<String> = (MAX_FAILURES..MAX_FAILURES + 5)
            .map(|i| format!("//p:{i}"))
            .collect();
        assert_eq!((s.unlisted_failed, s.unlisted_blocked.len()), (unlisted, 0));

        // A test's failed attempt past the list, the test then flaky: counted
        // past the list, but its label no failure of its own.
        let mut events: Vec<_> = (0..MAX_FAILURES)
            .map(|i| action(&format!("//p:{i}"), "Genrule", false))
            .collect();
        events.push(test_result("//t:flaky", 1, 1, 1, TestStatus::Failed));
        events.push(test_result("//t:fails", 1, 1, 1, TestStatus::Failed));
        events.push(test_summary("//t:flaky", TestStatus::Flaky));
        let s = summarize(&events);
        assert_eq!(
            (s.failures_not_listed, s.unlisted_failed),
            (2, vec!["//t:fails".to_owned()])
        );

        // A target past the list blocked by another's failure: its label
        // with the blocked ones.
        let mut events: Vec<_> = (0..MAX_FAILURES)
            .map(|i| action(&format!("//p:{i}"), "Genrule", false))
            .collect();
        let mut blocked = completed("//app:bin", "", false);
        blocked.children = vec![BuildEventId {
            id: Some(Id::ActionCompleted(ActionCompletedId {
                label: "//p:0".into(),
                primary_output: "bazel-out/p/0.out".into(),
                ..Default::default()
            })),
        }];
        events.push(blocked);
        let s = summarize(&events);
        assert_eq!(
            (s.unlisted_blocked, s.unlisted_failed.len()),
            (vec!["//app:bin".to_owned()], 0)
        );
    }
}
