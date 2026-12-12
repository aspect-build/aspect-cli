//! Two compact execution logs compared: every spawn whose action key moved,
//! why it moved, and which moves are the causes rather than their effects.
//!
//! Spawns are paired by key (their primary output, see
//! [`super::index::Spawn::key`]). Those left over pair when their keys
//! differ only in an output directory (`bazel-out/<config>/`) one log has
//! and the other lacks, as a configuration change renames it; the old
//! log's paths, arguments and environment values are then read in the new
//! log's terms. A pair
//! whose fingerprints match is unchanged and costs nothing more. Every
//! other pair is compared on each dimension of the action key: arguments,
//! environment, platform, attributes (timeout, cacheability, mnemonic,
//! label), input files and declared outputs, all of which are reported
//! rather than the first. When both logs carry the same action digest, the
//! key did not move (the visible differences were scrubbed), and only
//! outputs and exit codes are compared. A digest only one log records (it is
//! written only when a cache was in play) says nothing either way.
//!
//! A change is a *cause* when it starts in the spawn itself: a source file,
//! an environment variable, a flag. It is an *effect* when every input that
//! moved was written by another spawn that moved. Effects are folded under
//! their causes, which report how many spawns they invalidated, by mnemonic.
//! A spawn with a cause of its own is a cause even when it was also
//! invalidated; folding stops there, so a chain of causes is shown link by
//! link rather than as one tree.
//!
//! An argument change counts as an effect when every changed argument names
//! a path that moved. A renamed output directory is a cause of its own, of
//! every spawn whose paths it renamed: one that moved for nothing else is
//! folded under it.
//!
//! A spawn whose key did not move but whose exit code did is *flaky*, and
//! one whose outputs alone moved is *nondeterministic*. Both are causes:
//! whatever read those outputs moved because of them. A test's outputs (its
//! XML report carries timings) are expected to differ, so a test whose
//! outputs alone moved is *expected*, as is its XML spawn, which runs
//! `generate-xml.sh <test.log> <test.xml> <seconds> <exit code>`. An XML
//! spawn takes its environment from its test: when the test moved, it is
//! an effect of the test, whatever else moved in it.
//!
//! Runfiles trees are compared once each, as nodes of their own, however
//! many spawns read them, by their flattened contents; a spawn whose
//! runfiles tree moved is an effect of that tree. A spawn that gained or
//! lost a runfiles tree is a cause.
//!
//! A compact log records only the spawns Bazel ran or fetched from a cache.
//! A log from a warm output base leaves out what the action cache answered,
//! so a spawn it lacks may only look new: [`Diff::warnings`] says so when a
//! log reads outputs that only the other log records a spawn for.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::index::{Content, Leaf, Log, Spawn, SpawnKind, Str, in_exec_config};

/// How two logs differ.
#[derive(Debug, Serialize)]
pub struct Diff {
    pub summary: Counts,
    /// What makes the comparison less than it looks, such as a log from an
    /// incremental build.
    pub warnings: Vec<String>,
    /// The spawns, runfiles trees and output directory renames whose change
    /// started in themselves, most invalidating first.
    pub causes: Vec<Change>,
    /// The spawns that moved only because something they read moved.
    pub invalidated: Vec<Change>,
    /// Test spawns that differ only as a rerun of the test does: its
    /// outputs, and its XML report's arguments, which carry the duration.
    pub expected: Vec<Change>,
    pub only_old: OneSided,
    pub only_new: OneSided,
}

#[derive(Debug, Default, Serialize)]
pub struct Counts {
    /// Spawns present in both logs.
    pub compared: usize,
    pub unchanged: usize,
    /// Compared spawns whose action key or outputs moved: `causes`,
    /// `invalidated` and `expected` together.
    pub changed: usize,
    /// Changed spawns a change started in, `nondeterministic` and `flaky`
    /// among them.
    pub causes: usize,
    /// Changed spawns that moved only because something they read did.
    pub invalidated: usize,
    pub nondeterministic: usize,
    pub flaky: usize,
    pub expected: usize,
    /// Runfiles trees whose contents moved.
    pub runfiles: usize,
    /// Output directories renamed by a configuration change.
    pub configurations: usize,
    pub only_old: usize,
    pub only_new: usize,
}

/// The spawns only one log has.
#[derive(Debug, Default, Serialize)]
pub struct OneSided {
    pub total: usize,
    pub by_mnemonic: Vec<MnemonicCount>,
    /// Those no other spawn of the same side reads: where to start looking.
    pub top_level: Vec<SpawnRef>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct MnemonicCount {
    pub mnemonic: String,
    /// Whether these spawns build tools, in an exec configuration.
    pub as_tool: bool,
    pub count: usize,
}

/// Which spawn a change is about.
#[derive(Debug, Clone, Serialize)]
pub struct SpawnRef {
    pub key: String,
    pub mnemonic: String,
    pub label: String,
    pub kind: Kind,
    pub as_tool: bool,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Action,
    Test,
    TestXml,
    /// A runfiles tree, compared once however many spawns read it.
    Runfiles,
    /// An output directory a configuration change renamed: what every spawn
    /// whose paths alone moved with it moved because of.
    Configuration,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The action key moved.
    Changed,
    /// The key did not move but the outputs did.
    Nondeterministic,
    /// The key did not move but the exit code did.
    Flaky,
    /// A test's rerun: its outputs, or its XML report's arguments, moved.
    Expected,
    /// Only the new log has the spawn, and spawns it wrote moved.
    Added,
    /// Only the old log has the spawn, and spawns that read it moved.
    Removed,
}

/// One spawn's change.
#[derive(Debug, Serialize)]
pub struct Change {
    #[serde(flatten)]
    pub spawn: SpawnRef,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<ArgsChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub platform: Vec<ValueChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<ValueChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<PathChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<PathChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<Pair<i32>>,
    /// The action digest, when it moved and nothing recorded says why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_key: Option<Pair<String>>,
    /// The spawns (or runfiles trees) whose moved outputs this one read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub invalidated_by: Vec<String>,
    /// For a cause, the spawns it invalidated, transitively.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalidates: Option<Invalidates>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Pair<T> {
    pub old: T,
    pub new: T,
}

#[derive(Debug, Serialize)]
pub struct Invalidates {
    /// Spawns, by mnemonic in `by_mnemonic`.
    pub total: usize,
    /// Runfiles trees.
    pub runfiles: usize,
    pub by_mnemonic: Vec<MnemonicCount>,
}

/// A command line that moved, with the stretch that moved picked out: the
/// arguments both share at the start (`prefix`) and end (`suffix`) are
/// counted rather than repeated.
#[derive(Debug, Serialize)]
pub struct ArgsChange {
    pub old: Vec<String>,
    pub new: Vec<String>,
    pub prefix: usize,
    pub suffix: usize,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum How {
    Added,
    Removed,
    Changed,
}

/// An environment variable that moved. Values are shown only as short
/// hashes: an action's environment often holds credentials.
#[derive(Debug, Serialize)]
pub struct EnvChange {
    pub name: String,
    pub change: How,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ValueChange {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PathChange {
    pub path: String,
    pub change: How,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<ContentView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<ContentView>,
    /// Whether the input is one of the spawn's tools.
    #[serde(skip_serializing_if = "is_false")]
    pub tool: bool,
    /// The spawn, or runfiles tree, that wrote the moved input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub produced_by: Option<String>,
    /// For a file no spawn wrote (Bazel wrote it itself, as a parameter file
    /// or module map), the output directory rename (its key) it moved under:
    /// it may have moved with the rename alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renamed_dir: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// What a path held.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ContentView {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

impl ContentView {
    fn of(c: &Content) -> ContentView {
        let (kind, digest, size, target) = match c {
            Content::File(None) => ("file", None, Some(0), None),
            Content::File(Some(d)) => ("file", Some(d.hash.to_string()), Some(d.size), None),
            Content::Symlink(t) => ("symlink", None, None, Some(t.to_string())),
            Content::Directory(_) => ("directory", None, None, None),
            Content::Runfiles(_) => ("runfiles", None, None, None),
            Content::EmptyDirectory => ("empty_directory", None, None, None),
            Content::Missing => ("missing", None, None, None),
        };
        ContentView {
            kind,
            digest,
            size,
            target,
        }
    }
}

/// Read the compact logs at `old` and `new`, at once, and compare them.
pub fn diff_files(old: &Path, new: &Path) -> anyhow::Result<(Log, Log, Diff)> {
    let (old_log, new_log) = std::thread::scope(|s| {
        let reading = s.spawn(|| Log::read(old));
        let new_log = Log::read(new);
        (reading.join().expect("reading a log panicked"), new_log)
    });
    let old_log = old_log.map_err(|e| anyhow::anyhow!("{}: {e}", old.display()))?;
    let new_log = new_log.map_err(|e| anyhow::anyhow!("{}: {e}", new.display()))?;
    let d = diff(&old_log, &new_log)?;
    Ok((old_log, new_log, d))
}

/// Compare `old` with `new`. Fails when the logs were written with settings
/// that make every path or digest differ (a different digest function,
/// workspace name or repository layout), where a diff would only be noise.
pub fn diff(old: &Log, new: &Log) -> anyhow::Result<Diff> {
    comparable(old, new)?;
    let mut counts = Counts::default();
    let mut pairs = Vec::new();
    let mut unpaired_old = Vec::new();
    for (i, s) in old.spawns.iter().enumerate() {
        match new.by_key.get(&s.key) {
            Some(&j) => pairs.push((i, j)),
            None => unpaired_old.push(i),
        }
    }
    let unpaired_new: Vec<usize> = (0..new.spawns.len())
        .filter(|j| !old.by_key.contains_key(&new.spawns[*j].key))
        .collect();
    let (renamed, renames) = pair_renamed(old, new, &unpaired_old, &unpaired_new);
    let paired_old: HashSet<usize> = renamed.iter().map(|&(i, _)| i).collect();
    let paired_new: HashSet<usize> = renamed.iter().map(|&(_, j)| j).collect();
    let only_old: Vec<usize> = unpaired_old
        .into_iter()
        .filter(|i| !paired_old.contains(i))
        .collect();
    let only_new: Vec<usize> = unpaired_new
        .into_iter()
        .filter(|j| !paired_new.contains(j))
        .collect();
    pairs.extend(renamed);
    counts.compared = pairs.len();
    let moved_pairs: Vec<(usize, usize)> = pairs
        .into_iter()
        .filter(|&(i, j)| old.spawns[i].fingerprint != new.spawns[j].fingerprint)
        .collect();

    let mut nodes: Vec<Node> = par_map(&moved_pairs, |&(i, j)| compare(old, new, i, j, &renames))
        .into_iter()
        .flatten()
        .collect();
    // Each tree is compared with the one the old log's spawns read under
    // that name: a renamed directory's, or one the old log has under the
    // new name already. Should both be read, the renamed one's node is
    // told apart by its old path.
    let pairs: BTreeSet<(Str, Str)> = nodes
        .iter()
        .flat_map(|n| n.moved_trees.iter().cloned())
        .collect();
    let mut olds: HashMap<Str, usize> = HashMap::new();
    for (_, path) in &pairs {
        *olds.entry(path.clone()).or_default() += 1;
    }
    let tree_key: HashMap<(Str, Str), String> = pairs
        .iter()
        .map(|(was, path)| {
            let key = if olds[path] > 1 && was != path {
                format!("{path} (was {was})")
            } else {
                path.to_string()
            };
            ((was.clone(), path.clone()), key)
        })
        .collect();
    let pairs: Vec<(Str, Str)> = pairs.into_iter().collect();
    nodes.extend(
        par_map(&pairs, |(was, path)| {
            compare_runfiles(old, new, was, path, &tree_key[&(was.clone(), path.clone())])
        })
        .into_iter()
        .flatten(),
    );
    let key_of = |trees: &[(Str, Str)], path: &str| -> Option<String> {
        let pair = trees.iter().find(|(_, p)| **p == *path)?;
        tree_key.get(pair).cloned()
    };

    // A runfiles tree whose input set was laid out another way, or moved to
    // another output directory, can hold the same files: flattening it is
    // what decides, so a tree that is no node of its own did not move.
    let tree_nodes: HashSet<String> = nodes
        .iter()
        .filter(|n| n.change.spawn.kind == Kind::Runfiles)
        .map(|n| n.change.spawn.key.clone())
        .collect();
    for node in nodes.iter_mut() {
        node.change.inputs.retain(|i| {
            !is_both_runfiles(i)
                || key_of(&node.moved_trees, &i.path).is_some_and(|k| tree_nodes.contains(&k))
        });
        if node.spawn && !key_moved(node) {
            if let Some(keys) = node.digests.take() {
                node.change.action_key = Some(keys);
                node.local = true;
            } else if let Some((verdict, outputs)) = node.rerun.take() {
                node.change.verdict = verdict;
                node.change.outputs = outputs;
                node.local = true;
            } else {
                node.gone = true;
            }
        }
    }
    nodes.retain(|n| !n.gone);
    let used: BTreeSet<usize> = nodes
        .iter()
        .flat_map(|n| n.configs.iter().copied())
        .collect();
    for &r in &used {
        nodes.push(renames.node(r));
    }
    counts.unchanged = counts.compared - nodes.iter().filter(|n| n.spawn).count();

    // Every spawn that moved, by key: what an input that moved can be
    // traced to.
    let mut moved: HashMap<String, Origin> = HashMap::new();
    for node in &nodes {
        moved.insert(node.change.spawn.key.clone(), Origin::Node);
    }
    for &j in &only_new {
        moved.insert(new.spawns[j].key.to_string(), Origin::New(j));
    }
    for &i in &only_old {
        moved
            .entry(old.spawns[i].key.to_string())
            .or_insert(Origin::Old(i));
    }

    // Tests whose outputs alone moved: their XML spawns are expected too.
    let expected_tests: HashSet<String> = nodes
        .iter()
        .filter(|n| n.test && n.change.verdict == Verdict::Nondeterministic)
        .map(|n| n.change.spawn.key.clone())
        .collect();

    // Trace each moved input to the spawn that wrote it.
    let mut consumers: HashMap<String, Vec<usize>> = HashMap::new();
    for (n, node) in nodes.iter_mut().enumerate() {
        let mut causes: Vec<String> = node.configs.iter().map(|&r| renames.key(r)).collect();
        for input in node.change.inputs.iter_mut() {
            let source = node.sources.get(input.path.as_str()).cloned();
            let lookup = source.as_deref().unwrap_or(input.path.as_str());
            let producer = if is_both_runfiles(input) {
                // Compared as a node of its own.
                key_of(&node.moved_trees, &input.path)
            } else if is_runfiles(input) {
                // A tree only one log has moved the key whatever it holds.
                None
            } else {
                producer_of(new, lookup).or_else(|| {
                    // The old log names it as it was before a rename, and
                    // its producer, when paired across that rename, by the
                    // new log's name.
                    let key = producer_of(old, renames.back(lookup).as_deref().unwrap_or(lookup))?;
                    if moved.contains_key(&key) {
                        return Some(key);
                    }
                    Some(renames.path(&key).map_or(key, |(p, _)| p))
                })
            };
            match producer.filter(|p| moved.contains_key(p) && *p != node.change.spawn.key) {
                Some(p) => {
                    input.produced_by = Some(p.clone());
                    causes.push(p);
                }
                None => {
                    // The log records no contents for a file Bazel wrote
                    // itself (a parameter file, a module map): in a renamed
                    // directory it may have moved with the rename alone, or
                    // with a flag too, so the spawn stays a cause.
                    input.renamed_dir = renamed_dir(&renames, &node.configs, input);
                    node.local = true;
                }
            }
        }
        if let Some(test) = test_of_xml(&node.change) {
            let dir = &test[..test.len() - "test.log".len()];
            if expected_tests.contains(&test)
                || (!moved.contains_key(&test) && only_the_report_moved(&node.change, dir))
            {
                // Its arguments carry the test's duration and exit code and
                // it reads the test's log, all of which differ on every run.
                node.change.verdict = Verdict::Expected;
                causes.clear();
            } else if moved.contains_key(&test) {
                // The XML spawn re-derives its command line and environment
                // from the test: it moved because the test did.
                node.local = false;
                causes.push(test);
            }
        }
        causes.sort();
        causes.dedup();
        for c in &causes {
            consumers.entry(c.clone()).or_default().push(n);
        }
        node.change.invalidated_by = causes;
    }

    // A cause starts a change; everything else is folded under one.
    let is_cause: Vec<bool> = nodes
        .iter()
        .map(|n| n.local || n.change.invalidated_by.is_empty())
        .collect();
    let invalidates = |start: &str| -> Option<Invalidates> {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut queue: VecDeque<&str> = VecDeque::from([start]);
        while let Some(key) = queue.pop_front() {
            for &c in consumers.get(key).into_iter().flatten() {
                if !is_cause[c] && nodes[c].change.verdict != Verdict::Expected && seen.insert(c) {
                    queue.push_back(nodes[c].change.spawn.key.as_str());
                }
            }
        }
        if seen.is_empty() {
            return None;
        }
        let mut by: BTreeMap<(String, bool), usize> = BTreeMap::new();
        let mut runfiles = 0;
        for &c in &seen {
            let s = &nodes[c].change.spawn;
            if nodes[c].spawn {
                *by.entry((display_mnemonic(s), s.as_tool)).or_default() += 1;
            } else {
                runfiles += 1;
            }
        }
        Some(Invalidates {
            total: seen.len() - runfiles,
            runfiles,
            by_mnemonic: sorted_counts(by),
        })
    };

    let mut causes = Vec::new();
    let mut invalidated = Vec::new();
    let mut expected = Vec::new();
    let mut one_sided_causes: Vec<Change> = Vec::new();
    for (key, origin) in &moved {
        let (log, index, verdict) = match origin {
            Origin::New(j) => (new, *j, Verdict::Added),
            Origin::Old(i) => (old, *i, Verdict::Removed),
            Origin::Node => continue,
        };
        if let Some(inv) = invalidates(key) {
            let mut change = Change::new(spawn_ref(&log.spawns[index]), verdict);
            change.invalidates = Some(inv);
            one_sided_causes.push(change);
        }
    }
    let counted: Vec<Option<Invalidates>> = nodes
        .iter()
        .zip(&is_cause)
        .map(|(node, &cause)| cause.then(|| invalidates(&node.change.spawn.key)).flatten())
        .collect();
    for ((node, cause), inv) in nodes.into_iter().zip(is_cause).zip(counted) {
        let mut change = node.change;
        match change.spawn.kind {
            Kind::Runfiles => counts.runfiles += 1,
            Kind::Configuration => counts.configurations += 1,
            _ => counts.changed += 1,
        }
        if node.test && change.verdict == Verdict::Nondeterministic {
            change.verdict = Verdict::Expected;
        }
        match change.verdict {
            Verdict::Expected => {
                counts.expected += 1;
                expected.push(change);
                continue;
            }
            Verdict::Nondeterministic => counts.nondeterministic += 1,
            Verdict::Flaky => counts.flaky += 1,
            _ => {}
        }
        if cause {
            if node.spawn {
                counts.causes += 1;
            }
            change.invalidates = inv;
            causes.push(change);
        } else {
            if node.spawn {
                counts.invalidated += 1;
            }
            invalidated.push(change);
        }
    }
    causes.extend(one_sided_causes);
    let weight = |c: &Change| c.invalidates.as_ref().map_or(0, |i| i.total + i.runfiles);
    causes.sort_by(|a, b| {
        weight(b)
            .cmp(&weight(a))
            .then(a.spawn.key.cmp(&b.spawn.key))
    });
    invalidated.sort_by(|a, b| a.spawn.key.cmp(&b.spawn.key));
    expected.sort_by(|a, b| a.spawn.key.cmp(&b.spawn.key));
    counts.only_old = only_old.len();
    counts.only_new = only_new.len();
    let mut warnings = Vec::new();
    warnings.extend(incremental(
        old,
        new,
        &only_new,
        only_old.len(),
        "old",
        "new",
    ));
    warnings.extend(incremental(
        new,
        old,
        &only_old,
        only_new.len(),
        "new",
        "old",
    ));
    Ok(Diff {
        summary: counts,
        warnings,
        causes,
        invalidated,
        expected,
        only_old: one_sided(old, &only_old),
        only_new: one_sided(new, &only_new),
    })
}

/// Whether `log`, named `name`, lacks spawns a build from a fresh output
/// base would have recorded: it records none while `other` does, or it
/// read outputs of spawns only `other` (named `other_name`) records, which
/// Bazel's action cache answered. When it only lacks spawns, and has none
/// of its own, that may be why: a log cannot tell a spawn the action cache
/// answered from one its build did not need.
fn incremental(
    log: &Log,
    other: &Log,
    only_other: &[usize],
    only_log: usize,
    name: &str,
    other_name: &str,
) -> Option<String> {
    // A log cut short lacks spawns for that reason, which the caller says.
    if log.error.is_some() || other.error.is_some() {
        return None;
    }
    if log.spawns.is_empty() && !other.spawns.is_empty() {
        return Some(format!(
            "the {name} log records no spawns: its build ran nothing, so Bazel's action cache answered every action; compare builds that started from a fresh output base"
        ));
    }
    if only_other.is_empty() {
        return None;
    }
    let read = log.paths();
    let missing = only_other
        .iter()
        .filter(|&&j| {
            other.spawns[j]
                .outputs
                .iter()
                .any(|(p, _)| read.contains(&**p) && !log.producers.contains_key(&**p))
        })
        .count();
    let s = |n: usize| if n == 1 { "" } else { "s" };
    if missing > 0 {
        return Some(format!(
            "the {name} log reads the outputs of {missing} spawn{} it does not record, which the {other_name} log lists as its own: its build ran in a warm output base, where Bazel's action cache answered them; compare builds that started from a fresh output base",
            s(missing)
        ));
    }
    (only_log == 0).then(|| {
        let n = only_other.len();
        format!(
            "the {name} log lacks {n} spawn{} the {other_name} log records, and records none of its own: its build did not need them, or ran in a warm output base, where Bazel's action cache answered them; only builds that started from a fresh output base compare in full",
            s(n)
        )
    })
}

/// The output directories (`bazel-out/<config>/`) of one log renamed in the
/// other, as a configuration change renames them: learned from spawns that
/// pair only once the directory is set aside.
#[derive(Default)]
struct Renames {
    /// `(old, new)` directory names.
    dirs: Vec<(String, String)>,
}

impl Renames {
    fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }

    /// The key of rename `r`'s node: the new directory.
    fn key(&self, r: usize) -> String {
        format!("bazel-out/{}", self.dirs[r].1)
    }

    /// An old log's `path` in the new log's terms, and which rename that
    /// took.
    fn path(&self, path: &str) -> Option<(String, usize)> {
        let (dir, rest) = config_of(path)?;
        let r = self.dirs.iter().position(|(old, _)| old == dir)?;
        Some((format!("bazel-out/{}/{rest}", self.dirs[r].1), r))
    }

    /// A new log's `path` in the old log's terms.
    fn back(&self, path: &str) -> Option<String> {
        let (dir, rest) = config_of(path)?;
        let (old, _) = self.dirs.iter().find(|(_, new)| new == dir)?;
        Some(format!("bazel-out/{old}/{rest}"))
    }

    /// An old log's argument with every renamed directory in it renamed,
    /// recording each rename it took in `used`.
    fn arg(&self, arg: &Str, used: &mut BTreeSet<usize>) -> Str {
        if !arg.contains("bazel-out/") {
            return arg.clone();
        }
        let mut out = arg.to_string();
        for (r, (old, new)) in self.dirs.iter().enumerate() {
            let from = format!("bazel-out/{old}");
            let mut renamed = String::with_capacity(out.len());
            let mut rest = out.as_str();
            while let Some(at) = rest.find(&from) {
                let end = at + from.len();
                let bounded = rest[end..]
                    .chars()
                    .next()
                    .is_none_or(|c| c == '/' || !is_name_char(c));
                renamed.push_str(&rest[..at]);
                if bounded {
                    renamed.push_str("bazel-out/");
                    renamed.push_str(new);
                    used.insert(r);
                } else {
                    renamed.push_str(&from);
                }
                rest = &rest[end..];
            }
            renamed.push_str(rest);
            out = renamed;
        }
        if out == **arg {
            arg.clone()
        } else {
            Str::from(out)
        }
    }

    /// The node standing for rename `r`: a cause of every spawn that moved
    /// only because of it.
    fn node(&self, r: usize) -> Node {
        let (old, new) = &self.dirs[r];
        let mut change = Change::new(
            SpawnRef {
                key: self.key(r),
                mnemonic: "Configuration".to_string(),
                label: String::new(),
                kind: Kind::Configuration,
                as_tool: new.contains("-exec"),
            },
            Verdict::Changed,
        );
        change.attributes.push(ValueChange {
            name: "output directory".to_string(),
            old: Some(format!("bazel-out/{old}")),
            new: Some(format!("bazel-out/{new}")),
        });
        Node {
            change,
            local: true,
            spawn: false,
            test: false,
            moved_trees: Vec::new(),
            sources: HashMap::new(),
            configs: Vec::new(),
            digests: None,
            rerun: None,
            gone: false,
        }
    }
}

/// The renamed directory, of those `configs` names, that `input` is in,
/// when it is in both logs: one only one log has did not move with a
/// rename.
fn renamed_dir(renames: &Renames, configs: &[usize], input: &PathChange) -> Option<String> {
    if input.change != How::Changed {
        return None;
    }
    let (dir, _) = config_of(&input.path)?;
    let r = *configs.iter().find(|&&r| renames.dirs[r].1 == dir)?;
    Some(renames.key(r))
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'
}

/// `bazel-out/<config>/<rest>` as `(config, rest)`.
fn config_of(path: &str) -> Option<(&str, &str)> {
    path.strip_prefix("bazel-out/")?.split_once('/')
}

/// Pair the spawns left unpaired whose keys differ only in an output
/// directory that one log has and the other does not, each pairing only
/// when one spawn on each side matches, by the rest of its key and its
/// mnemonic. Each old directory maps to the new one most of its spawns
/// pair with.
fn pair_renamed(
    old: &Log,
    new: &Log,
    unpaired_old: &[usize],
    unpaired_new: &[usize],
) -> (Vec<(usize, usize)>, Renames) {
    if unpaired_old.is_empty() || unpaired_new.is_empty() {
        return (Vec::new(), Renames::default());
    }
    // The output directories a log's spawns are keyed in: only one the
    // other log lacks can be renamed. A path a log merely reads does not
    // count, as an action no spawn ran (a file write, an action-cache hit)
    // can have written it under the new name already.
    let dirs = |log: &Log| -> HashSet<String> {
        log.spawns
            .iter()
            .filter_map(|s| config_of(&s.key).map(|(d, _)| d.to_string()))
            .collect()
    };
    let (old_dirs, new_dirs) = (dirs(old), dirs(new));
    let index = |log: &Log, spawns: &[usize], gone: &HashSet<String>| {
        let mut by: HashMap<(String, String), Vec<usize>> = HashMap::new();
        for &s in spawns {
            let spawn = &log.spawns[s];
            if let Some((dir, rest)) = config_of(&spawn.key)
                && !gone.contains(dir)
            {
                by.entry((rest.to_string(), spawn.mnemonic.to_string()))
                    .or_default()
                    .push(s);
            }
        }
        by
    };
    // Only a directory one log lacks can have been renamed.
    let old_by = index(old, unpaired_old, &new_dirs);
    let new_by = index(new, unpaired_new, &old_dirs);
    let dir = |log: &Log, s: usize| {
        config_of(&log.spawns[s].key)
            .map(|(d, _)| d.to_string())
            .unwrap_or_default()
    };
    // Spawns that match one to one vote on where each directory went; each
    // old directory goes to one new one and no two to the same, the best
    // supported first. A directory chosen leaves the groups, so a library
    // built both for the target and as a tool votes for the other one's
    // rename next.
    let mut chosen: BTreeMap<String, String> = BTreeMap::new();
    let mut taken: HashSet<String> = HashSet::new();
    loop {
        let mut votes: BTreeMap<(String, String), usize> = BTreeMap::new();
        for (rest, olds) in &old_by {
            let Some(news) = new_by.get(rest) else {
                continue;
            };
            let olds: Vec<String> = olds
                .iter()
                .map(|&i| dir(old, i))
                .filter(|a| !chosen.contains_key(a))
                .collect();
            let news: Vec<String> = news
                .iter()
                .map(|&j| dir(new, j))
                .filter(|b| !taken.contains(b))
                .collect();
            if let ([a], [b]) = (olds.as_slice(), news.as_slice()) {
                *votes.entry((a.clone(), b.clone())).or_default() += 1;
            }
        }
        let mut ranked: Vec<((String, String), usize)> = votes.into_iter().collect();
        ranked.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
        let before = chosen.len();
        for ((a, b), _) in ranked {
            if !chosen.contains_key(&a) && !taken.contains(&b) {
                taken.insert(b.clone());
                chosen.insert(a, b);
            }
        }
        if chosen.len() == before {
            break;
        }
    }
    // Then a spawn pairs when it is the only one of its directory on each
    // side, which also pairs a library built both for the target and as a
    // tool when both directories were renamed.
    let mut pairs = Vec::new();
    for (rest, olds) in &old_by {
        let Some(news) = new_by.get(rest) else {
            continue;
        };
        for &i in olds {
            let a = dir(old, i);
            let Some(b) = chosen.get(&a) else {
                continue;
            };
            let js: Vec<usize> = news
                .iter()
                .copied()
                .filter(|&j| dir(new, j) == *b)
                .collect();
            let alone = olds.iter().filter(|&&k| dir(old, k) == a).count() == 1;
            if let ([j], true) = (js.as_slice(), alone) {
                pairs.push((i, *j));
            }
        }
    }
    let renames = Renames {
        dirs: chosen.into_iter().collect(),
    };
    (pairs, renames)
}

/// A runfiles tree in both logs: one only one log has moved the spawn's
/// key whatever it holds.
fn is_both_runfiles(input: &PathChange) -> bool {
    input.old.as_ref().is_some_and(|c| c.kind == "runfiles")
        && input.new.as_ref().is_some_and(|c| c.kind == "runfiles")
}

fn is_runfiles(input: &PathChange) -> bool {
    input.old.as_ref().is_some_and(|c| c.kind == "runfiles")
        || input.new.as_ref().is_some_and(|c| c.kind == "runfiles")
}

/// Whether a spawn's node still records a reason its action key moved, or
/// a verdict of its own.
fn key_moved(node: &Node) -> bool {
    let c = &node.change;
    c.verdict != Verdict::Changed
        || c.args.is_some()
        || !c.env.is_empty()
        || !c.platform.is_empty()
        || !c.attributes.is_empty()
        || !c.inputs.is_empty()
        || !c.outputs.is_empty()
        || c.action_key.is_some()
        || !node.configs.is_empty()
}

/// What moved between two runs of the same action: a flaky one's exit code
/// (with any outputs that moved), or a nondeterministic one's outputs.
fn rerun(
    old_exit: i32,
    new_exit: i32,
    outputs: Vec<PathChange>,
) -> Option<(Verdict, Vec<PathChange>)> {
    if old_exit != new_exit {
        let moved = outputs
            .into_iter()
            .filter(|o| o.change == How::Changed)
            .collect();
        Some((Verdict::Flaky, moved))
    } else if outputs.iter().any(|o| o.change == How::Changed) {
        Some((Verdict::Nondeterministic, outputs))
    } else {
        None
    }
}

enum Origin {
    Node,
    New(usize),
    Old(usize),
}

/// A spawn or runfiles tree that moved, before it is placed among the
/// causes or effects.
struct Node {
    change: Change,
    /// Whether some of the change starts in the node itself.
    local: bool,
    /// A spawn, as opposed to a runfiles tree.
    spawn: bool,
    test: bool,
    /// Runfiles trees among its inputs whose contents may have moved: the
    /// old log's path, then the new log's.
    moved_trees: Vec<(Str, Str)>,
    /// For a runfiles member, the exec path of the artifact behind it.
    sources: HashMap<String, String>,
    /// The output directory renames (`Renames`) the spawn's paths took.
    configs: Vec<usize>,
    /// Its action digests, when both logs record them and they differ.
    digests: Option<Pair<String>>,
    /// What moved between the two runs, for a spawn whose key moved only by
    /// runfiles trees: its verdict should the trees turn out the same.
    rerun: Option<(Verdict, Vec<PathChange>)>,
    /// Whether nothing is left to report of it.
    gone: bool,
}

impl Change {
    fn new(spawn: SpawnRef, verdict: Verdict) -> Change {
        Change {
            spawn,
            verdict,
            args: None,
            env: Vec::new(),
            platform: Vec::new(),
            attributes: Vec::new(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            exit_code: None,
            action_key: None,
            invalidated_by: Vec::new(),
            invalidates: None,
        }
    }
}

fn comparable(old: &Log, new: &Log) -> anyhow::Result<()> {
    let (Some(a), Some(b)) = (&old.invocation, &new.invocation) else {
        return Ok(());
    };
    let mut differ = Vec::new();
    if a.hash_function != b.hash_function {
        differ.push(format!(
            "the digest function ({} and {})",
            a.hash_function, b.hash_function
        ));
    }
    if a.workspace_runfiles_directory != b.workspace_runfiles_directory {
        differ.push(format!(
            "the workspace's runfiles directory ({} and {}): one build used Bzlmod and the other did not",
            a.workspace_runfiles_directory, b.workspace_runfiles_directory
        ));
    }
    if a.sibling_repository_layout != b.sibling_repository_layout {
        differ.push("--experimental_sibling_repository_layout".to_string());
    }
    if differ.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "the two builds differ in {}, which changes every path or digest they record; compare builds made with the same settings",
        differ.join(" and ")
    )
}

fn spawn_ref(s: &Spawn) -> SpawnRef {
    SpawnRef {
        key: s.key.to_string(),
        mnemonic: s.mnemonic.to_string(),
        label: s.label.to_string(),
        kind: match s.kind {
            SpawnKind::Action => Kind::Action,
            SpawnKind::Test => Kind::Test,
            SpawnKind::TestXml => Kind::TestXml,
        },
        as_tool: s.as_tool,
    }
}

/// How a spawn's mnemonic is counted: a test's XML spawn shares the test's
/// `TestRunner` mnemonic, so it is told apart.
fn display_mnemonic(s: &SpawnRef) -> String {
    match s.kind {
        Kind::TestXml => format!("{} (XML)", s.mnemonic),
        _ => s.mnemonic.clone(),
    }
}

fn sorted_counts(by: BTreeMap<(String, bool), usize>) -> Vec<MnemonicCount> {
    let mut v: Vec<MnemonicCount> = by
        .into_iter()
        .map(|((mnemonic, as_tool), count)| MnemonicCount {
            mnemonic,
            as_tool,
            count,
        })
        .collect();
    v.sort_by(|a, b| b.count.cmp(&a.count).then(a.cmp(b)));
    v
}

/// The spawn that wrote `path` in `log`, following symlink actions, which
/// run no spawn, to the file they point at.
fn producer_of(log: &Log, path: &str) -> Option<String> {
    let mut path = path;
    for _ in 0..64 {
        if let Some(&i) = log.producers.get(path) {
            return Some(log.spawns[i].key.to_string());
        }
        match log.symlinks.get(path) {
            Some(target) => path = target,
            None => break,
        }
    }
    // A member of a directory output is written by the directory's spawn.
    let mut dir = path;
    while let Some((parent, _)) = dir.rsplit_once('/') {
        if let Some(&i) = log.producers.get(parent) {
            return Some(log.spawns[i].key.to_string());
        }
        dir = parent;
    }
    None
}

/// For a test's XML spawn, the key of the test spawn whose log it reads:
/// `<dir>/test.log` beside its `<dir>/test.xml`.
fn test_of_xml(change: &Change) -> Option<String> {
    if change.spawn.kind != Kind::TestXml {
        return None;
    }
    let dir = change.spawn.key.strip_suffix("/test.xml")?;
    Some(format!("{dir}/test.log"))
}

/// Whether all that moved in a test's XML spawn is what a rerun of the
/// test moves: its arguments, and what it reads from the test's `dir`.
fn only_the_report_moved(c: &Change, dir: &str) -> bool {
    (c.args.is_some() || !c.inputs.is_empty())
        && c.inputs.iter().all(|i| i.path.starts_with(dir))
        && c.env.is_empty()
        && c.platform.is_empty()
        && c.attributes.is_empty()
        && c.outputs.iter().all(|o| o.change == How::Changed)
        && c.action_key.is_none()
}

fn one_sided(log: &Log, spawns: &[usize]) -> OneSided {
    let mut by: BTreeMap<(String, bool), usize> = BTreeMap::new();
    for &s in spawns {
        let r = spawn_ref(&log.spawns[s]);
        *by.entry((display_mnemonic(&r), r.as_tool)).or_default() += 1;
    }
    let read = log.read_by(spawns.iter().copied());
    let mut top_level: Vec<SpawnRef> = spawns
        .iter()
        .map(|&s| &log.spawns[s])
        .filter(|s| !s.outputs.iter().any(|(p, _)| read.contains(p)) && !read.contains(&s.key))
        .map(spawn_ref)
        .collect();
    top_level.sort_by(|a, b| a.key.cmp(&b.key));
    OneSided {
        total: spawns.len(),
        by_mnemonic: sorted_counts(by),
        top_level,
    }
}

/// Compare spawn `i` of `old` with spawn `j` of `new`, which pair and whose
/// fingerprints differ. None when nothing that differs is reportable:
/// arguments or inputs scrubbed from an action key both logs agree on, or
/// outputs listed in another order.
fn compare(old: &Log, new: &Log, i: usize, j: usize, renames: &Renames) -> Option<Node> {
    let (a, b) = (&old.spawns[i], &new.spawns[j]);
    let mut change = Change::new(spawn_ref(b), Verdict::Changed);
    let mut local = false;
    let mut moved_trees = Vec::new();
    let mut used: BTreeSet<usize> = BTreeSet::new();

    // A digest is recorded only when a cache was in play: missing on either
    // side, it says nothing.
    let digests = match (&a.digest, &b.digest) {
        (Some(x), Some(y)) => Some((x, y)),
        _ => None,
    };
    let same_key = digests.is_some_and(|(x, y)| x == y);
    let mut changed_paths: (HashSet<Str>, HashSet<Str>) = (HashSet::new(), HashSet::new());
    if !same_key {
        for (name, x, y) in [
            ("mnemonic", a.mnemonic.to_string(), b.mnemonic.to_string()),
            ("label", a.label.to_string(), b.label.to_string()),
            (
                "timeout",
                timeout(a.timeout_millis),
                timeout(b.timeout_millis),
            ),
            (
                "remotable",
                a.remotable.to_string(),
                b.remotable.to_string(),
            ),
            (
                "cacheable",
                a.cacheable.to_string(),
                b.cacheable.to_string(),
            ),
            (
                "remote_cacheable",
                a.remote_cacheable.to_string(),
                b.remote_cacheable.to_string(),
            ),
        ] {
            if x != y {
                change.attributes.push(ValueChange {
                    name: name.to_string(),
                    old: Some(x),
                    new: Some(y),
                });
            }
        }
        let old_env: Vec<(Str, Str)> = if renames.is_empty() {
            a.env.to_vec()
        } else {
            a.env
                .iter()
                .map(|(k, v)| (k.clone(), renames.arg(v, &mut used)))
                .collect()
        };
        change.env = env_changes(&old_env, &b.env);
        change.platform = map_changes(&a.platform, &b.platform);
        local |= !change.attributes.is_empty() || !change.platform.is_empty();
        if old.set_hash(a.input_set) != new.set_hash(b.input_set)
            || old.set_hash(a.tool_set) != new.set_hash(b.tool_set)
        {
            let inputs = old.inputs(a.input_set);
            // An input keeps its old name when the spawn also read the path
            // a rename would give it: the two stay apart, and one the new
            // build no longer reads is removed.
            let own: HashSet<Str> = if renames.is_empty() {
                HashSet::new()
            } else {
                inputs.keys().cloned().collect()
            };
            let mut to_new = |p: Str| -> Str {
                match renames.path(&p) {
                    Some((q, r)) if !own.contains(q.as_str()) => {
                        used.insert(r);
                        Str::from(q)
                    }
                    _ => p,
                }
            };
            let tools: HashSet<Str> = old
                .tool_paths(a.tool_set)
                .into_iter()
                .map(&mut to_new)
                .chain(new.tool_paths(b.tool_set))
                .collect();
            // Each input in the new log's terms, and the name the old log
            // read it by.
            let mut before: HashMap<Str, Leaf> = HashMap::new();
            let mut old_names: HashMap<Str, Str> = HashMap::new();
            for (p, l) in inputs {
                let as_new = to_new(p.clone());
                old_names.insert(as_new.clone(), p);
                before.insert(as_new, l);
            }
            let after = new.inputs(b.input_set);
            change.inputs = path_changes(&before, &after, &tools, &mut changed_paths);
            for input in &change.inputs {
                if is_both_runfiles(input) {
                    let path = Str::from(input.path.as_str());
                    let was = old_names
                        .get(&path)
                        .cloned()
                        .unwrap_or_else(|| path.clone());
                    moved_trees.push((was, path));
                }
            }
        }
    }

    let old_outputs: Vec<(Str, Content)> = a
        .outputs
        .iter()
        .map(|(p, c)| (renamed(renames, p.clone(), &mut used), c.clone()))
        .collect();
    let outputs = output_changes(&old_outputs, &b.outputs, &mut changed_paths);
    let declared_moved = !same_key && outputs.iter().any(|o| o.change != How::Changed);
    local |= declared_moved;
    if !same_key {
        let old_args: Vec<Str> = if renames.is_empty() {
            a.args.to_vec()
        } else {
            a.args.iter().map(|x| renames.arg(x, &mut used)).collect()
        };
        if *old_args != *b.args {
            let args = args_change(&old_args, &b.args);
            local |= !explained(&args, &changed_paths);
            change.args = Some(args);
        }
    }
    if same_key {
        used.clear();
    }
    // Bazel names a test's TEST_TMPDIR after the test's executable path: it
    // moves with the output directory.
    local |= change
        .env
        .iter()
        .any(|e| used.is_empty() || e.name != "TEST_TMPDIR");
    let key_moved = !change.attributes.is_empty()
        || !change.env.is_empty()
        || !change.platform.is_empty()
        || !change.inputs.is_empty()
        || change.args.is_some()
        || declared_moved;
    let moved_dirs = !used.is_empty();
    let only_trees = change.args.is_none()
        && change.env.is_empty()
        && change.platform.is_empty()
        && change.attributes.is_empty()
        && !declared_moved
        && !moved_dirs
        && !change.inputs.is_empty()
        && change
            .inputs
            .iter()
            .all(|i| moved_trees.iter().any(|(_, t)| **t == *i.path));

    if !key_moved
        && !moved_dirs
        && let Some((x, y)) = digests
        && x != y
    {
        change.action_key = Some(Pair {
            old: x.hash.to_string(),
            new: y.hash.to_string(),
        });
        local = true;
    }
    // Kept for a spawn whose key moved only by runfiles trees, which may
    // turn out to hold the same files.
    let mut later = None;
    if !key_moved && !moved_dirs && change.action_key.is_none() {
        // The same action, run twice: how it ended, or what it wrote, moved.
        if let Some((verdict, moved)) = rerun(a.exit_code, b.exit_code, outputs) {
            change.verdict = verdict;
            change.outputs = moved;
            local = true;
        }
    } else if only_trees {
        later = rerun(a.exit_code, b.exit_code, outputs);
    } else if declared_moved {
        change.outputs = outputs
            .into_iter()
            .filter(|o| o.change != How::Changed)
            .collect();
    }
    if a.exit_code != b.exit_code {
        change.exit_code = Some(Pair {
            old: a.exit_code,
            new: b.exit_code,
        });
    }
    let reportable = change.verdict != Verdict::Changed
        || key_moved
        || moved_dirs
        || change.action_key.is_some()
        || change.exit_code.is_some();
    if !reportable {
        return None;
    }
    let test = matches!(b.kind, SpawnKind::Test | SpawnKind::TestXml);
    Some(Node {
        change,
        local,
        spawn: true,
        test,
        moved_trees,
        sources: HashMap::new(),
        configs: used.into_iter().collect(),
        rerun: later,
        digests: digests.filter(|(x, y)| x != y).map(|(x, y)| Pair {
            old: x.hash.to_string(),
            new: y.hash.to_string(),
        }),
        gone: false,
    })
}

/// An old log's `path` in the new log's terms.
fn renamed(renames: &Renames, path: Str, used: &mut BTreeSet<usize>) -> Str {
    if renames.is_empty() {
        return path;
    }
    match renames.path(&path) {
        Some((p, r)) => {
            used.insert(r);
            Str::from(p)
        }
        None => path,
    }
}

/// Compare the old log's runfiles tree at `was` with the new log's at
/// `path`, as a node of its own named `key`. None when either log lacks it
/// or nothing in it moved.
fn compare_runfiles(old: &Log, new: &Log, was: &str, path: &Str, key: &str) -> Option<Node> {
    let a = old.runfiles_tree(was)?;
    let b = new.runfiles_tree(path)?;
    let (before, after) = (old.runfiles(a), new.runfiles(b));
    let mut changed_paths = (HashSet::new(), HashSet::new());
    let inputs = path_changes(&before, &after, &HashSet::new(), &mut changed_paths);
    if inputs.is_empty() {
        return None;
    }
    let mut sources = HashMap::new();
    for input in &inputs {
        let source = after
            .get(input.path.as_str())
            .or_else(|| before.get(input.path.as_str()))
            .and_then(|l| l.source.clone());
        if let Some(s) = source {
            sources.insert(input.path.clone(), s.to_string());
        }
    }
    let mut change = Change::new(
        SpawnRef {
            key: key.to_string(),
            mnemonic: "Runfiles".to_string(),
            label: runfiles_owner(new, path).unwrap_or_default(),
            kind: Kind::Runfiles,
            as_tool: in_exec_config(path),
        },
        Verdict::Changed,
    );
    change.inputs = inputs;
    Some(Node {
        change,
        local: false,
        spawn: false,
        test: false,
        moved_trees: Vec::new(),
        sources,
        configs: Vec::new(),
        digests: None,
        rerun: None,
        gone: false,
    })
}

/// The target a runfiles tree belongs to: the one whose spawn or symlink
/// action wrote the binary the tree sits beside (`<binary>.runfiles`).
fn runfiles_owner(log: &Log, tree: &str) -> Option<String> {
    let binary = tree.strip_suffix(".runfiles")?;
    if let Some(&i) = log.producers.get(binary) {
        return Some(log.spawns[i].label.to_string());
    }
    log.symlink_labels.get(binary).map(|l| l.to_string())
}

fn timeout(millis: i64) -> String {
    if millis == 0 {
        return "none".to_string();
    }
    if millis % 1000 == 0 {
        format!("{}s", millis / 1000)
    } else {
        format!("{millis}ms")
    }
}

/// A short hash of an environment value: enough to tell values apart, and
/// to check against a value of one's own, without printing a secret.
fn value_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

fn env_changes(a: &[(Str, Str)], b: &[(Str, Str)]) -> Vec<EnvChange> {
    merge(a, b)
        .into_iter()
        .map(|(name, x, y)| EnvChange {
            name: name.to_string(),
            change: how(x.is_some(), y.is_some()),
            old: x.map(value_hash),
            new: y.map(value_hash),
        })
        .collect()
}

fn map_changes(a: &[(Str, Str)], b: &[(Str, Str)]) -> Vec<ValueChange> {
    merge(a, b)
        .into_iter()
        .map(|(name, x, y)| ValueChange {
            name: name.to_string(),
            old: x.map(|v| v.to_string()),
            new: y.map(|v| v.to_string()),
        })
        .collect()
}

/// The names whose values differ between two sorted name/value lists.
fn merge<'a>(
    a: &'a [(Str, Str)],
    b: &'a [(Str, Str)],
) -> Vec<(&'a str, Option<&'a str>, Option<&'a str>)> {
    let x: BTreeMap<&str, &str> = a.iter().map(|(k, v)| (&**k, &**v)).collect();
    let y: BTreeMap<&str, &str> = b.iter().map(|(k, v)| (&**k, &**v)).collect();
    let names: std::collections::BTreeSet<&str> = x.keys().chain(y.keys()).copied().collect();
    names
        .into_iter()
        .filter_map(|n| {
            let (old, new) = (x.get(n).copied(), y.get(n).copied());
            (old != new).then_some((n, old, new))
        })
        .collect()
}

fn how(old: bool, new: bool) -> How {
    match (old, new) {
        (false, true) => How::Added,
        (true, false) => How::Removed,
        _ => How::Changed,
    }
}

/// The paths whose contents differ between two flattened sets, sorted, with
/// each moved path recorded in `changed` as `(old side, new side)`.
fn path_changes(
    before: &HashMap<Str, Leaf>,
    after: &HashMap<Str, Leaf>,
    tools: &HashSet<Str>,
    changed: &mut (HashSet<Str>, HashSet<Str>),
) -> Vec<PathChange> {
    let mut out = Vec::new();
    for (path, l) in before {
        match after.get(path) {
            Some(m) if m.content == l.content => {}
            other => {
                if other.is_none() {
                    changed.0.insert(path.clone());
                }
                out.push(PathChange {
                    path: path.to_string(),
                    change: if other.is_some() {
                        How::Changed
                    } else {
                        How::Removed
                    },
                    old: Some(ContentView::of(&l.content)),
                    new: other.map(|m| ContentView::of(&m.content)),
                    tool: tools.contains(path),
                    produced_by: None,
                    renamed_dir: None,
                });
            }
        }
    }
    for (path, m) in after {
        if !before.contains_key(path) {
            changed.1.insert(path.clone());
            out.push(PathChange {
                path: path.to_string(),
                change: How::Added,
                old: None,
                new: Some(ContentView::of(&m.content)),
                tool: tools.contains(path),
                produced_by: None,
                renamed_dir: None,
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn output_changes(
    a: &[(Str, Content)],
    b: &[(Str, Content)],
    changed: &mut (HashSet<Str>, HashSet<Str>),
) -> Vec<PathChange> {
    let before: HashMap<Str, Leaf> = a
        .iter()
        .map(|(p, c)| {
            (
                p.clone(),
                Leaf {
                    content: c.clone(),
                    source: None,
                },
            )
        })
        .collect();
    let after: HashMap<Str, Leaf> = b
        .iter()
        .map(|(p, c)| {
            (
                p.clone(),
                Leaf {
                    content: c.clone(),
                    source: None,
                },
            )
        })
        .collect();
    path_changes(&before, &after, &HashSet::new(), changed)
}

fn args_change(a: &[Str], b: &[Str]) -> ArgsChange {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    ArgsChange {
        old: a.iter().map(|s| s.to_string()).collect(),
        new: b.iter().map(|s| s.to_string()).collect(),
        prefix,
        suffix,
    }
}

/// Whether every argument that moved names a path that moved: the command
/// line changed because its inputs or outputs were renamed, not on its own.
fn explained(args: &ArgsChange, paths: &(HashSet<Str>, HashSet<Str>)) -> bool {
    if paths.0.is_empty() && paths.1.is_empty() {
        return false;
    }
    let old = &args.old[args.prefix..args.old.len() - args.suffix];
    let new = &args.new[args.prefix..args.new.len() - args.suffix];
    old.iter().all(|a| names_one(a, &paths.0)) && new.iter().all(|a| names_one(a, &paths.1))
}

/// Whether `arg` names a path of `paths`: one of its words (split at `=`,
/// `:`, `,`, `;`, `@` and spaces) is one, as is, or after a two-character
/// flag (`-I<path>`). A few paths are searched for anywhere in it.
fn names_one(arg: &str, paths: &HashSet<Str>) -> bool {
    if paths.len() <= 8 {
        return paths.iter().any(|p| arg.contains(&**p));
    }
    arg.split(['=', ':', ',', ';', '@', ' ']).any(|w| {
        paths.contains(w)
            || (w.starts_with('-') && w.get(2..).is_some_and(|rest| paths.contains(rest)))
    })
}

/// `f` over `items`, spread across the machine's cores, in order.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len().max(1));
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else {
                            break;
                        };
                        out.push((i, f(item)));
                    }
                    out
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("a diff worker panicked"))
            .collect()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execlog::analysis::index::testing::*;

    const OUT: &str = "bazel-out/k8-fastbuild/bin";

    fn log(entries: Vec<axl_proto::tools::protos::ExecLogEntry>) -> Log {
        let mut all = vec![invocation()];
        all.extend(entries);
        Log::from_entries(all)
    }

    /// A compile that reads `src` and writes `a.o`, and a link that reads
    /// `a.o` and writes `bin`.
    fn build(src: &str, obj: &str) -> Log {
        log(vec![
            file(1, "pkg/a.c", src),
            set(2, &[1], &[]),
            file(3, &format!("{OUT}/pkg/a.o"), obj),
            spawn(SpawnSpec {
                mnemonic: "CppCompile",
                inputs: 2,
                outputs: &[3],
                digest: Some(src),
                ..Default::default()
            }),
            set(4, &[3], &[]),
            file(5, &format!("{OUT}/pkg/bin"), obj),
            spawn(SpawnSpec {
                mnemonic: "CppLink",
                inputs: 4,
                outputs: &[5],
                digest: Some(obj),
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn the_same_build_twice_has_nothing_to_explain() {
        let d = diff(&build("s1", "o1"), &build("s1", "o1")).unwrap();
        assert_eq!(
            (d.summary.compared, d.summary.unchanged, d.summary.changed),
            (2, 2, 0)
        );
        assert!(d.causes.is_empty() && d.invalidated.is_empty());
    }

    #[test]
    fn a_source_edit_is_the_cause_and_what_reads_its_output_is_folded_under_it() {
        let d = diff(&build("s1", "o1"), &build("s2", "o2")).unwrap();
        assert_eq!(d.causes.len(), 1);
        let cause = &d.causes[0];
        assert_eq!(cause.spawn.key, format!("{OUT}/pkg/a.o"));
        assert_eq!(cause.inputs.len(), 1);
        assert_eq!(cause.inputs[0].path, "pkg/a.c");
        assert_eq!(cause.inputs[0].produced_by, None);
        let inv = cause.invalidates.as_ref().unwrap();
        assert_eq!(inv.total, 1);
        assert_eq!(inv.by_mnemonic[0].mnemonic, "CppLink");
        assert_eq!(d.invalidated.len(), 1);
        assert_eq!(d.invalidated[0].invalidated_by, [format!("{OUT}/pkg/a.o")]);
        assert_eq!(
            d.invalidated[0].inputs[0].produced_by.as_deref(),
            Some(cause.spawn.key.as_str())
        );
    }

    #[test]
    fn an_edit_that_compiles_to_the_same_object_stops_at_the_compile() {
        let d = diff(&build("s1", "o1"), &build("s2", "o1")).unwrap();
        assert_eq!(d.summary.changed, 1);
        assert_eq!(d.causes.len(), 1);
        assert!(d.causes[0].invalidates.is_none());
    }

    fn one(env: &[(&str, &str)], digest: &str, out: &str, exit_code: i32) -> Log {
        log(vec![
            file(1, &format!("{OUT}/pkg/out"), out),
            spawn(SpawnSpec {
                env,
                outputs: &[1],
                digest: Some(digest),
                exit_code,
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn an_environment_change_shows_hashes_not_values() {
        let d = diff(
            &one(&[("TOKEN", "secret1")], "k1", "o", 0),
            &one(&[("TOKEN", "secret2")], "k2", "o", 0),
        )
        .unwrap();
        let env = &d.causes[0].env;
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].name, "TOKEN");
        let shown = serde_json::to_string(&env[0]).unwrap();
        assert!(!shown.contains("secret"), "{shown}");
        assert!(env[0].old.as_deref().unwrap().starts_with("sha256:"));
    }

    #[test]
    fn a_change_the_action_key_does_not_cover_is_not_reported() {
        let d = diff(
            &one(&[("A", "1")], "k", "o", 0),
            &one(&[("A", "2")], "k", "o", 0),
        )
        .unwrap();
        assert_eq!((d.summary.changed, d.summary.unchanged), (0, 1));
    }

    #[test]
    fn the_same_key_with_other_outputs_is_nondeterministic() {
        let d = diff(&one(&[], "k", "o1", 0), &one(&[], "k", "o2", 0)).unwrap();
        assert_eq!(d.summary.nondeterministic, 1);
        assert_eq!(d.causes[0].verdict, Verdict::Nondeterministic);
        assert_eq!(d.causes[0].outputs[0].path, format!("{OUT}/pkg/out"));
    }

    #[test]
    fn the_same_key_with_another_exit_code_is_flaky() {
        let d = diff(&one(&[], "k", "o", 0), &one(&[], "k", "o", 1)).unwrap();
        assert_eq!(d.summary.flaky, 1);
        assert_eq!(d.causes[0].verdict, Verdict::Flaky);
        assert_eq!(
            d.causes[0].exit_code.as_ref().map(|p| (p.old, p.new)),
            Some((0, 1))
        );
    }

    #[test]
    fn a_key_that_moved_for_no_recorded_reason_names_the_keys() {
        let d = diff(&one(&[], "k1", "o", 0), &one(&[], "k2", "o", 0)).unwrap();
        let key = d.causes[0].action_key.as_ref().unwrap();
        assert_eq!((key.old.as_str(), key.new.as_str()), ("k1", "k2"));
    }

    #[test]
    fn builds_with_other_digest_functions_are_refused() {
        let a = Log::from_entries([invocation_with("SHA-256", "_main")]);
        let b = Log::from_entries([invocation_with("BLAKE3", "_main")]);
        let err = diff(&a, &b).unwrap_err().to_string();
        assert!(err.contains("digest function"), "{err}");
    }

    /// A test run and its XML report.
    fn test(timeout_millis: i64, seconds: &'static str, log_hash: &str) -> Log {
        let dir = "bazel-out/k8-fastbuild/testlogs/pkg/t";
        log(vec![
            file(1, &format!("{dir}/test.xml"), "x"),
            file(2, &format!("{dir}/test.outputs/outputs.zip"), log_hash),
            spawn(SpawnSpec {
                mnemonic: "TestRunner",
                args: &["external/bazel_tools/tools/test/test-setup.sh", "pkg/t"],
                outputs: &[1, 2],
                timeout_millis,
                digest: Some(if timeout_millis == 300_000 {
                    "k300"
                } else {
                    "k60"
                }),
                ..Default::default()
            }),
            file(3, &format!("{dir}/test.log"), log_hash),
            set(4, &[3], &[]),
            file(5, &format!("{dir}/test.xml"), seconds),
            spawn(SpawnSpec {
                mnemonic: "TestRunner",
                args: Box::leak(Box::new([
                    "external/bazel_tools/tools/test/generate-xml.sh",
                    "test.log",
                    "test.xml",
                    seconds,
                    "0",
                ])),
                inputs: 4,
                outputs: &[5],
                digest: Some(seconds),
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn a_test_run_twice_differs_only_in_expected_ways() {
        let d = diff(&test(300_000, "5", "l1"), &test(300_000, "4", "l2")).unwrap();
        assert!(
            d.causes.is_empty(),
            "{:?}",
            d.causes.iter().map(|c| &c.spawn.key).collect::<Vec<_>>()
        );
        assert_eq!(d.summary.expected, 2);
        assert_eq!(d.summary.nondeterministic, 0);
    }

    #[test]
    fn a_tests_report_is_folded_under_the_test() {
        let d = diff(&test(300_000, "5", "l1"), &test(60_000, "4", "l2")).unwrap();
        assert_eq!(d.causes.len(), 1);
        assert!(d.causes[0].spawn.key.ends_with("/test.log"));
        assert_eq!(d.causes[0].attributes[0].name, "timeout");
        assert_eq!(
            d.causes[0].invalidates.as_ref().unwrap().by_mnemonic[0].mnemonic,
            "TestRunner (XML)"
        );
        assert!(d.invalidated[0].spawn.key.ends_with("/test.xml"));
    }

    /// A test that reads a runfiles tree holding `data`.
    fn with_runfiles(data: &str) -> Log {
        log(vec![
            file(1, "pkg/data.txt", data),
            set(2, &[1], &[]),
            runfiles_tree(3, &format!("{OUT}/pkg/t.runfiles"), 2),
            set(4, &[3], &[]),
            file(5, &format!("{OUT}/pkg/out"), data),
            spawn(SpawnSpec {
                inputs: 4,
                outputs: &[5],
                digest: Some(data),
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn a_runfiles_tree_is_compared_once_as_a_cause_of_its_own() {
        let d = diff(&with_runfiles("d1"), &with_runfiles("d2")).unwrap();
        assert_eq!(d.causes.len(), 1);
        let tree = &d.causes[0];
        assert_eq!(tree.spawn.kind, Kind::Runfiles);
        assert_eq!(tree.inputs[0].path, "_main/pkg/data.txt");
        assert_eq!(tree.invalidates.as_ref().unwrap().total, 1);
        assert_eq!(
            d.invalidated[0].inputs[0].produced_by.as_deref(),
            Some(tree.spawn.key.as_str())
        );
        // Only spawns are counted as changed.
        assert_eq!(d.summary.changed, 1);
    }

    /// A generator that writes `header`, and a compile that reads it.
    fn generated(header: &str) -> Log {
        log(vec![
            file(1, &format!("{OUT}/pkg/{header}"), "h"),
            spawn(SpawnSpec {
                mnemonic: "Gen",
                outputs: &[1],
                ..Default::default()
            }),
            set(2, &[1], &[]),
            file(3, &format!("{OUT}/pkg/out"), header),
            spawn(SpawnSpec {
                inputs: 2,
                outputs: &[3],
                digest: Some(header),
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn spawns_only_one_log_has_are_causes_of_what_reads_their_outputs() {
        let d = diff(&generated("old.h"), &generated("new.h")).unwrap();
        assert_eq!((d.summary.only_old, d.summary.only_new), (1, 1));
        let verdicts: Vec<_> = d
            .causes
            .iter()
            .map(|c| (c.verdict, c.invalidates.as_ref().map(|i| i.total)))
            .collect();
        assert_eq!(
            verdicts,
            [(Verdict::Added, Some(1)), (Verdict::Removed, Some(1))]
        );
        assert_eq!(d.invalidated.len(), 1);
        assert_eq!(
            d.invalidated[0].invalidated_by,
            [format!("{OUT}/pkg/new.h"), format!("{OUT}/pkg/old.h")]
        );
        // No other spawn only the new log has reads the generator's output.
        assert_eq!(d.only_new.top_level.len(), 1);
    }

    #[test]
    fn arguments_that_only_name_moved_paths_do_not_make_a_cause() {
        let old: HashSet<Str> = ["bazel-out/k8-opt/bin/a".into()].into();
        let new: HashSet<Str> = ["bazel-out/k8-dbg/bin/a".into()].into();
        let args = args_change(
            &["cc".into(), "-o".into(), "bazel-out/k8-opt/bin/a".into()],
            &["cc".into(), "-o".into(), "bazel-out/k8-dbg/bin/a".into()],
        );
        assert_eq!((args.prefix, args.suffix), (2, 0));
        assert!(explained(&args, &(old.clone(), new.clone())));
        let flag = args_change(&["cc".into(), "-O1".into()], &["cc".into(), "-O2".into()]);
        assert!(!explained(&flag, &(old, new)));
    }

    #[test]
    fn a_test_that_starts_failing_is_flaky_however_its_outputs_moved() {
        let run = |out: &str, exit_code| {
            log(vec![
                file(1, "bazel-out/k8-fastbuild/testlogs/pkg/t/test.xml", "x"),
                file(
                    2,
                    "bazel-out/k8-fastbuild/testlogs/pkg/t/test.outputs/outputs.zip",
                    out,
                ),
                spawn(SpawnSpec {
                    mnemonic: "TestRunner",
                    args: &["external/bazel_tools/tools/test/test-setup.sh", "pkg/t"],
                    outputs: &[1, 2],
                    digest: Some("k"),
                    exit_code,
                    ..Default::default()
                }),
            ])
        };
        let d = diff(&run("z1", 0), &run("z2", 1)).unwrap();
        assert_eq!((d.summary.flaky, d.summary.expected), (1, 0));
        assert_eq!(d.causes[0].verdict, Verdict::Flaky);
    }

    #[test]
    fn a_digest_only_one_log_records_says_nothing() {
        let with = |digest| {
            log(vec![
                file(1, &format!("{OUT}/pkg/out"), "o"),
                spawn(SpawnSpec {
                    outputs: &[1],
                    digest,
                    ..Default::default()
                }),
            ])
        };
        let d = diff(&with(None), &with(Some("k"))).unwrap();
        assert_eq!((d.summary.changed, d.summary.unchanged), (0, 1));
    }

    #[test]
    fn an_attribute_the_action_key_does_not_cover_is_not_reported() {
        let with = |remotable| {
            log(vec![
                file(1, &format!("{OUT}/pkg/out"), "o"),
                spawn(SpawnSpec {
                    outputs: &[1],
                    digest: Some("k"),
                    remotable,
                    ..Default::default()
                }),
            ])
        };
        let d = diff(&with(true), &with(false)).unwrap();
        assert_eq!((d.summary.changed, d.summary.unchanged), (0, 1));
    }

    #[test]
    fn a_runfiles_tree_with_the_same_files_in_another_shape_did_not_move() {
        let shaped = |nested: bool| {
            let mut e = vec![file(1, "pkg/a.txt", "a"), file(2, "pkg/b.txt", "b")];
            if nested {
                e.push(set(3, &[1], &[]));
                e.push(set(4, &[2], &[3]));
            } else {
                e.push(set(4, &[1, 2], &[]));
            }
            e.push(runfiles_tree(5, &format!("{OUT}/pkg/t.runfiles"), 4));
            e.push(set(6, &[5], &[]));
            e.push(file(7, &format!("{OUT}/pkg/out"), "o"));
            e.push(spawn(SpawnSpec {
                inputs: 6,
                outputs: &[7],
                ..Default::default()
            }));
            log(e)
        };
        let d = diff(&shaped(false), &shaped(true)).unwrap();
        assert!(
            d.causes.is_empty(),
            "{:?}",
            d.causes.iter().map(|c| &c.spawn.key).collect::<Vec<_>>()
        );
        assert_eq!((d.summary.changed, d.summary.unchanged), (0, 1));
    }

    #[test]
    fn a_runfiles_tree_two_spawns_read_is_one_node() {
        let two = |data: &str| {
            log(vec![
                file(1, "pkg/data.txt", data),
                set(2, &[1], &[]),
                runfiles_tree(3, &format!("{OUT}/pkg/t.runfiles"), 2),
                set(4, &[3], &[]),
                file(5, &format!("{OUT}/pkg/out1"), data),
                spawn(SpawnSpec {
                    inputs: 4,
                    outputs: &[5],
                    digest: Some(data),
                    ..Default::default()
                }),
                file(6, &format!("{OUT}/pkg/out2"), data),
                spawn(SpawnSpec {
                    inputs: 4,
                    outputs: &[6],
                    digest: Some(data),
                    ..Default::default()
                }),
            ])
        };
        let d = diff(&two("d1"), &two("d2")).unwrap();
        assert_eq!(d.causes.len(), 1);
        let inv = d.causes[0].invalidates.as_ref().unwrap();
        assert_eq!((inv.total, inv.runfiles), (2, 0));
        assert_eq!(
            (
                d.summary.changed,
                d.summary.causes,
                d.summary.invalidated,
                d.summary.runfiles
            ),
            (2, 0, 2, 1)
        );
    }

    /// A compile in output directory `dir` with `copt`, and a link of its
    /// object, also in `dir`.
    fn configured(dir: &str, copt: &str) -> Log {
        let out = format!("bazel-out/{dir}/bin");
        let obj = format!("{out}/pkg/a.o");
        let bin = format!("{out}/pkg/bin");
        let compile_args: Vec<&'static str> = ["cc", "-c", copt, "-o", obj.as_str(), "pkg/a.c"]
            .iter()
            .map(|a| &*Box::leak(a.to_string().into_boxed_str()))
            .collect();
        let link_args: Vec<&'static str> = ["ld", "-o", bin.as_str(), obj.as_str()]
            .iter()
            .map(|a| &*Box::leak(a.to_string().into_boxed_str()))
            .collect();
        log(vec![
            file(1, "pkg/a.c", "src"),
            set(2, &[1], &[]),
            file(3, &obj, "obj"),
            spawn(SpawnSpec {
                mnemonic: "CppCompile",
                args: Box::leak(compile_args.into_boxed_slice()),
                inputs: 2,
                outputs: &[3],
                ..Default::default()
            }),
            set(4, &[3], &[]),
            file(5, &bin, "bin"),
            spawn(SpawnSpec {
                mnemonic: "CppLink",
                args: Box::leak(link_args.into_boxed_slice()),
                inputs: 4,
                outputs: &[5],
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn spawns_in_a_renamed_output_directory_pair_and_fold_under_the_rename() {
        let d = diff(
            &configured("k8-fastbuild", "-O0"),
            &configured("k8-fastbuild-x", "-O0"),
        )
        .unwrap();
        assert_eq!(
            (d.summary.compared, d.summary.only_old, d.summary.only_new),
            (2, 0, 0)
        );
        assert_eq!(d.summary.configurations, 1);
        assert_eq!(d.causes.len(), 1);
        let rename = &d.causes[0];
        assert_eq!(rename.spawn.kind, Kind::Configuration);
        assert_eq!(
            rename.attributes[0].old.as_deref(),
            Some("bazel-out/k8-fastbuild")
        );
        assert_eq!(rename.invalidates.as_ref().unwrap().total, 2);
        assert_eq!(d.summary.invalidated, 2);
    }

    #[test]
    fn a_flag_that_renames_the_output_directory_is_a_cause_of_its_own_too() {
        let d = diff(
            &configured("k8-fastbuild", "-O0"),
            &configured("k8-opt", "-O2"),
        )
        .unwrap();
        let compile = d
            .causes
            .iter()
            .find(|c| c.spawn.mnemonic == "CppCompile")
            .unwrap();
        let args = compile.args.as_ref().unwrap();
        assert_eq!(
            &args.old[args.prefix..args.old.len() - args.suffix],
            ["-O0"]
        );
        assert_eq!(compile.invalidated_by, ["bazel-out/k8-opt"]);
        assert!(d.invalidated.iter().any(|c| c.spawn.mnemonic == "CppLink"));
    }

    #[test]
    fn a_log_from_a_warm_output_base_is_called_out() {
        let warm = log(vec![
            file(1, &format!("{OUT}/pkg/a.o"), "o"),
            set(2, &[1], &[]),
            file(3, &format!("{OUT}/pkg/bin"), "b1"),
            spawn(SpawnSpec {
                mnemonic: "CppLink",
                inputs: 2,
                outputs: &[3],
                ..Default::default()
            }),
        ]);
        let d = diff(&warm, &build("s1", "b2")).unwrap();
        assert_eq!(d.warnings.len(), 1, "{:?}", d.warnings);
        assert!(
            d.warnings[0].starts_with("the old log reads the outputs of 1 spawn"),
            "{}",
            d.warnings[0]
        );
        let empty = log(vec![]);
        let d = diff(&empty, &build("s1", "o1")).unwrap();
        assert!(
            d.warnings[0].contains("records no spawns"),
            "{:?}",
            d.warnings
        );
    }

    #[test]
    fn many_moved_paths_are_matched_by_word() {
        let old: HashSet<Str> = (0..100)
            .map(|i| Str::from(format!("bazel-out/a/bin/c{i}.jar")))
            .collect();
        let new: HashSet<Str> = (0..100)
            .map(|i| Str::from(format!("bazel-out/b/bin/c{i}.jar")))
            .collect();
        let cp = |side: &HashSet<Str>| -> Str {
            let mut v: Vec<&str> = side.iter().map(|p| &**p).collect();
            v.sort();
            Str::from(v.join(":"))
        };
        let args = args_change(
            &["javac".into(), "-cp".into(), cp(&old)],
            &["javac".into(), "-cp".into(), cp(&new)],
        );
        assert!(explained(&args, &(old.clone(), new.clone())));
        let flag = args_change(
            &["javac".into(), "-g".into()],
            &["javac".into(), "-O".into()],
        );
        assert!(!explained(&flag, &(old, new)));
    }

    #[test]
    fn a_file_bazel_wrote_in_a_renamed_directory_keeps_its_reader_a_cause() {
        let linked = |dir: &str, params_size: usize| {
            let params = format!("bazel-out/{dir}/bin/pkg/bin-0.params");
            let bin = format!("bazel-out/{dir}/bin/pkg/bin");
            log(vec![
                file(1, &params, &"p".repeat(params_size)),
                set(2, &[1], &[]),
                file(3, &bin, "bin"),
                spawn(SpawnSpec {
                    mnemonic: "CppLink",
                    inputs: 2,
                    outputs: &[3],
                    ..Default::default()
                }),
            ])
        };
        // Whether it moved with the rename alone, or with a flag too, the
        // log cannot tell: its contents are not recorded.
        let d = diff(&linked("k8-fastbuild", 100), &linked("k8-fastbuild-x", 104)).unwrap();
        assert_eq!((d.summary.causes, d.summary.invalidated), (1, 0));
        let link = d
            .causes
            .iter()
            .find(|c| c.spawn.mnemonic == "CppLink")
            .unwrap();
        assert_eq!(
            link.inputs[0].renamed_dir.as_deref(),
            Some("bazel-out/k8-fastbuild-x")
        );
        assert_eq!(link.invalidated_by, ["bazel-out/k8-fastbuild-x"]);
    }

    fn leak(v: Vec<String>) -> &'static [&'static str] {
        let v: Vec<&'static str> = v
            .into_iter()
            .map(|s| &*Box::leak(s.into_boxed_str()))
            .collect();
        Box::leak(v.into_boxed_slice())
    }

    /// The same library compiled for the target and as a tool, plus one
    /// spawn of each configuration's own.
    fn two_configs(target: &str, exec: &str) -> Log {
        let mut e = vec![file(1, "base/util.c", "src"), set(2, &[1], &[])];
        let mut id = 10;
        for dir in [target, exec] {
            for name in [
                "base/_objs/util/util.o",
                &format!("only_{}.o", if dir == target { "t" } else { "e" }),
            ] {
                let out = format!("bazel-out/{dir}/bin/{name}");
                e.push(file(id, &out, "obj"));
                e.push(spawn(SpawnSpec {
                    mnemonic: "CppCompile",
                    args: leak(vec![
                        "cc".into(),
                        "-o".into(),
                        out.clone(),
                        "base/util.c".into(),
                    ]),
                    inputs: 2,
                    outputs: Box::leak(Box::new([id])),
                    ..Default::default()
                }));
                id += 1;
            }
        }
        log(e)
    }

    #[test]
    fn a_library_built_for_target_and_tool_pairs_when_both_configs_rename() {
        let d = diff(
            &two_configs("k8-fastbuild", "k8-opt-exec-ST-aaaa"),
            &two_configs("k8-fastbuild-ST-bbbb", "k8-opt-exec-ST-cccc"),
        )
        .unwrap();
        assert_eq!(d.summary.configurations, 2);
        assert_eq!(
            (d.summary.compared, d.summary.only_old, d.summary.only_new),
            (4, 0, 0)
        );
    }

    /// A tool run from its runfiles tree, which writes `out`; the tree's
    /// input set is nested or flat; a reader of `out`.
    fn tool_run(nested: bool, out: &str) -> Log {
        let mut e = vec![file(1, "pkg/a.txt", "a"), file(2, "pkg/b.txt", "b")];
        if nested {
            e.push(set(3, &[1], &[]));
            e.push(set(4, &[2], &[3]));
        } else {
            e.push(set(4, &[1, 2], &[]));
        }
        e.push(runfiles_tree(
            5,
            "bazel-out/k8-fastbuild/bin/pkg/tool.runfiles",
            4,
        ));
        e.push(set(6, &[5], &[]));
        e.push(file(7, "bazel-out/k8-fastbuild/bin/pkg/gen.out", out));
        e.push(spawn(SpawnSpec {
            inputs: 6,
            outputs: &[7],
            ..Default::default()
        }));
        e.push(set(8, &[7], &[]));
        e.push(file(9, "bazel-out/k8-fastbuild/bin/pkg/read.out", out));
        e.push(spawn(SpawnSpec {
            inputs: 8,
            outputs: &[9],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn a_nondeterministic_spawn_reading_a_reshaped_runfiles_tree_is_reported() {
        let d = diff(&tool_run(false, "o1"), &tool_run(true, "o2")).unwrap();
        let causes: Vec<_> = d
            .causes
            .iter()
            .map(|c| (c.spawn.key.clone(), c.verdict))
            .collect();
        assert_eq!(d.summary.nondeterministic, 1, "causes: {causes:?}");
    }

    /// A generator that writes `outs`, in that order.
    fn gen_outs(outs: &[&str]) -> Log {
        let mut e = Vec::new();
        let mut ids = Vec::new();
        for (n, o) in outs.iter().enumerate() {
            e.push(file(
                n as u32 + 1,
                &format!("bazel-out/k8-fastbuild/bin/pkg/{o}"),
                o,
            ));
            ids.push(n as u32 + 1);
        }
        e.push(spawn(SpawnSpec {
            mnemonic: "Gen",
            outputs: Box::leak(ids.into_boxed_slice()),
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn a_spawn_whose_first_output_changed_is_no_warm_output_base() {
        // Two clean builds; the generator gained an output listed first.
        let d = diff(
            &gen_outs(&["a.h", "a.c"]),
            &gen_outs(&["a.pb", "a.h", "a.c"]),
        )
        .unwrap();
        assert!(d.warnings.is_empty(), "{:?}", d.warnings);
    }

    /// A compile in `dir` reading `hdrs` generated by one generator each.
    fn removed_gen(dir: &str, hdrs: &[&str]) -> Log {
        let mut e = vec![];
        let mut ins = vec![];
        for (id, h) in (1..).zip(hdrs) {
            let p = format!("bazel-out/{dir}/bin/pkg/{h}");
            e.push(file(id, &p, h));
            e.push(spawn(SpawnSpec {
                mnemonic: "Gen",
                label: Box::leak(format!("//pkg:{h}").into_boxed_str()),
                outputs: Box::leak(Box::new([id])),
                ..Default::default()
            }));
            ins.push(id);
        }
        e.push(set(100, &ins, &[]));
        let obj = format!("bazel-out/{dir}/bin/pkg/a.o");
        e.push(file(101, &obj, "obj"));
        e.push(spawn(SpawnSpec {
            mnemonic: "CppCompile",
            args: leak(vec!["cc".into(), "-o".into(), obj.clone()]),
            inputs: 100,
            outputs: &[101],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn an_input_a_removed_spawn_wrote_in_a_renamed_directory_is_traced_to_it() {
        // Plain: the removed generator is the cause.
        let d = diff(
            &removed_gen("k8-fastbuild", &["a.h", "b.h"]),
            &removed_gen("k8-fastbuild", &["a.h"]),
        )
        .unwrap();
        let plain: Vec<_> = d
            .causes
            .iter()
            .map(|c| (c.spawn.key.clone(), c.verdict))
            .collect();
        // Renamed: the same, plus the rename.
        let d = diff(
            &removed_gen("k8-fastbuild", &["a.h", "b.h"]),
            &removed_gen("k8-fastbuild-x", &["a.h"]),
        )
        .unwrap();
        let renamed: Vec<_> = d
            .causes
            .iter()
            .map(|c| {
                (
                    c.spawn.key.clone(),
                    c.verdict,
                    c.invalidates.as_ref().map(|i| i.total),
                )
            })
            .collect();
        let compile = d
            .causes
            .iter()
            .chain(&d.invalidated)
            .find(|c| c.spawn.mnemonic == "CppCompile")
            .unwrap();
        assert_eq!(
            compile.inputs[0].produced_by.as_deref(),
            Some("bazel-out/k8-fastbuild/bin/pkg/b.h"),
            "plain {plain:?} renamed {renamed:?}"
        );
    }

    #[test]
    fn a_log_that_only_lacks_spawns_may_be_from_a_warm_output_base() {
        let one = |extra: bool| {
            let mut e = vec![
                file(1, &format!("{OUT}/pkg/a"), "a"),
                spawn(SpawnSpec {
                    outputs: &[1],
                    ..Default::default()
                }),
            ];
            if extra {
                e.push(file(2, &format!("{OUT}/pkg/b"), "b"));
                e.push(spawn(SpawnSpec {
                    outputs: &[2],
                    ..Default::default()
                }));
            }
            log(e)
        };
        let d = diff(&one(true), &one(false)).unwrap();
        assert_eq!(d.warnings.len(), 1, "{:?}", d.warnings);
        assert!(d.warnings[0].starts_with(
            "the new log lacks 1 spawn the old log records, and records none of its own: its build did not need them, or"
        ));
        assert!(diff(&one(false), &one(false)).unwrap().warnings.is_empty());
    }

    #[test]
    fn a_tool_directory_whose_spawns_all_share_a_target_spawn_s_path_is_renamed_too() {
        // No spawn of the exec directory is alone in its group: the library
        // is built in both directories, and the target has one of its own.
        let two = |target: &str, exec: &str| {
            let mut e = vec![file(1, "base/util.c", "src"), set(2, &[1], &[])];
            let mut outs = vec![
                format!("bazel-out/{target}/bin/base/util.o"),
                format!("bazel-out/{exec}/bin/base/util.o"),
                format!("bazel-out/{target}/bin/only_t.o"),
            ];
            for (id, out) in (10..).zip(outs.drain(..)) {
                e.push(file(id, &out, "obj"));
                e.push(spawn(SpawnSpec {
                    mnemonic: "CppCompile",
                    args: leak(vec!["cc".into(), "-o".into(), out.clone()]),
                    inputs: 2,
                    outputs: Box::leak(Box::new([id])),
                    ..Default::default()
                }));
            }
            log(e)
        };
        let d = diff(
            &two("k8-fastbuild-ST-aaaa", "k8-opt-exec-ST-bbbb"),
            &two("k8-fastbuild-ST-cccc", "k8-opt-exec-ST-dddd"),
        )
        .unwrap();
        assert_eq!(d.summary.configurations, 2);
        assert_eq!(
            (d.summary.compared, d.summary.only_old, d.summary.only_new),
            (3, 0, 0)
        );
    }

    /// A generator in `dir` writing `outs` (its key the first), and a
    /// compile reading all of them.
    fn gen_then_compile(dir: &str, outs: &[&str]) -> Log {
        let mut e = vec![];
        let mut ids = vec![];
        for (id, h) in (1..).zip(outs) {
            e.push(file(id, &format!("bazel-out/{dir}/bin/pkg/{h}"), h));
            ids.push(id);
        }
        e.push(spawn(SpawnSpec {
            mnemonic: "Gen",
            outputs: Box::leak(ids.clone().into_boxed_slice()),
            ..Default::default()
        }));
        e.push(set(100, &ids, &[]));
        let obj = format!("bazel-out/{dir}/bin/pkg/a.o");
        e.push(file(101, &obj, "obj"));
        e.push(spawn(SpawnSpec {
            mnemonic: "CppCompile",
            args: leak(vec!["cc".into(), "-o".into(), obj.clone()]),
            inputs: 100,
            outputs: &[101],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn a_removed_input_is_traced_to_its_producer_paired_across_a_rename() {
        let tag = |d: &Diff| {
            d.causes
                .iter()
                .chain(&d.invalidated)
                .find(|c| c.spawn.mnemonic == "CppCompile")
                .map(|c| (c.inputs[0].produced_by.clone(), c.invalidated_by.clone()))
        };
        let plain = diff(
            &gen_then_compile("k8-fastbuild", &["a.h", "b.h"]),
            &gen_then_compile("k8-fastbuild", &["a.h"]),
        )
        .unwrap();
        let renamed = diff(
            &gen_then_compile("k8-fastbuild", &["a.h", "b.h"]),
            &gen_then_compile("k8-fastbuild-x", &["a.h"]),
        )
        .unwrap();
        assert_eq!(
            tag(&plain).unwrap().0.as_deref(),
            Some("bazel-out/k8-fastbuild/bin/pkg/a.h")
        );
        assert_eq!(
            tag(&renamed).unwrap().0.as_deref(),
            Some("bazel-out/k8-fastbuild-x/bin/pkg/a.h")
        );
    }

    /// A spawn reading `a`, plus a runfiles tree when `tree`, ending `exit`.
    fn tree_added(tree: bool, exit: i32) -> Log {
        let mut e = vec![
            file(1, "pkg/a.txt", "a"),
            set(2, &[1], &[]),
            runfiles_tree(3, &format!("{OUT}/pkg/tool.runfiles"), 2),
        ];
        e.push(if tree {
            set(4, &[1, 3], &[])
        } else {
            set(4, &[1], &[])
        });
        e.push(file(5, &format!("{OUT}/pkg/out"), "o"));
        e.push(spawn(SpawnSpec {
            inputs: 4,
            outputs: &[5],
            exit_code: exit,
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn a_spawn_gaining_a_runfiles_tree_keeps_its_exit_code_change() {
        let d = diff(&tree_added(false, 0), &tree_added(true, 1)).unwrap();
        assert_eq!(d.summary.changed, 1, "{:?}", d.summary);
    }

    #[test]
    fn a_spawn_gaining_a_runfiles_tree_changed() {
        let d = diff(&tree_added(false, 0), &tree_added(true, 0)).unwrap();
        assert_eq!(d.summary.changed, 1, "{:?}", d.summary);
    }

    /// A link reading its params file; in `dir`, with `extra` an input
    /// only it reads: a runfiles tree when `tree`, else a file Bazel wrote.
    fn link_gains(dir: &str, extra: bool, tree: bool) -> Log {
        let params = format!("bazel-out/{dir}/bin/pkg/bin-0.params");
        let mut e = vec![
            file(1, &params, "p"),
            file(6, "pkg/data.txt", "d"),
            set(7, &[6], &[]),
        ];
        let extra_path = if tree {
            format!("bazel-out/{dir}/bin/pkg/tool.runfiles")
        } else {
            format!("bazel-out/{dir}/bin/pkg/extra.params")
        };
        if tree {
            e.push(runfiles_tree(8, &extra_path, 7));
        } else {
            e.push(file(8, &extra_path, "x"));
        }
        e.push(if extra {
            set(2, &[1, 8], &[])
        } else {
            set(2, &[1], &[])
        });
        e.push(file(3, &format!("bazel-out/{dir}/bin/pkg/bin"), "bin"));
        e.push(spawn(SpawnSpec {
            mnemonic: "CppLink",
            inputs: 2,
            outputs: &[3],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn an_input_gained_under_a_renamed_directory_did_not_move_with_it() {
        for tree in [false, true] {
            let d = diff(
                &link_gains("k8-fastbuild", false, tree),
                &link_gains("k8-fastbuild-x", true, tree),
            )
            .unwrap();
            let link = d
                .causes
                .iter()
                .find(|c| c.spawn.mnemonic == "CppLink")
                .unwrap();
            let added = link.inputs.iter().find(|i| i.change == How::Added).unwrap();
            assert_eq!(
                added.renamed_dir, None,
                "an added input cannot have moved with a rename (tree={tree})"
            );
        }
    }

    /// A tree holding `data` that a genrule reads, and a link that reads it
    /// too when `gains`.
    fn shared_tree(data: &str, gains: bool) -> Log {
        let mut e = vec![
            file(1, "pkg/data.txt", data),
            set(2, &[1], &[]),
            runfiles_tree(3, &format!("{OUT}/pkg/tool.runfiles"), 2),
            set(4, &[3], &[]),
            file(5, &format!("{OUT}/pkg/b"), "b"),
            spawn(SpawnSpec {
                inputs: 4,
                outputs: &[5],
                ..Default::default()
            }),
            file(6, "pkg/x.txt", "x"),
        ];
        e.push(if gains {
            set(7, &[6, 3], &[])
        } else {
            set(7, &[6], &[])
        });
        e.push(file(8, &format!("{OUT}/pkg/a"), "a"));
        e.push(spawn(SpawnSpec {
            mnemonic: "CppLink",
            inputs: 7,
            outputs: &[8],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn a_spawn_gaining_a_tree_that_moved_elsewhere_is_a_cause() {
        let d = diff(&shared_tree("d1", false), &shared_tree("d2", true)).unwrap();
        let link = d
            .causes
            .iter()
            .find(|c| c.spawn.mnemonic == "CppLink")
            .unwrap();
        assert_eq!(link.inputs[0].change, How::Added);
        assert_eq!(link.inputs[0].produced_by, None);
    }

    /// A tool spawn in an exec directory reading a tree in `k8-fastbuild`,
    /// and a generator whose directory is `gen_dir` (renamed between logs).
    fn exec_reads_tree(gen_dir: &str, data: &str) -> Log {
        log(vec![
            file(1, "pkg/data.txt", data),
            set(2, &[1], &[]),
            runfiles_tree(3, "bazel-out/k8-fastbuild/bin/pkg/tool.runfiles", 2),
            set(4, &[3], &[]),
            file(5, "bazel-out/k8-opt-exec-X/bin/pkg/s", "s"),
            spawn(SpawnSpec {
                mnemonic: "Tool",
                inputs: 4,
                outputs: &[5],
                ..Default::default()
            }),
            file(6, &format!("bazel-out/{gen_dir}/bin/pkg/g"), "g"),
            spawn(SpawnSpec {
                mnemonic: "Gen",
                outputs: &[6],
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn a_tree_under_a_rename_target_the_old_log_has_is_compared_there() {
        let d = diff(
            &exec_reads_tree("k8-fastbuild-ST-1", "d1"),
            &exec_reads_tree("k8-fastbuild", "d2"),
        )
        .unwrap();
        assert!(
            d.causes
                .iter()
                .chain(&d.invalidated)
                .any(|c| c.spawn.mnemonic == "Tool"),
            "the tool spawn whose tree's data moved is dropped"
        );
    }

    /// A compile in `dir` reading a header in `k8-opt` that no spawn in the
    /// log wrote (a non-spawn action's output, or an action-cache hit).
    fn reads_opt_header(dir: &str) -> Log {
        let out = format!("bazel-out/{dir}/bin/pkg/a.o");
        log(vec![
            file(1, "bazel-out/k8-opt/bin/gen/h.h", "h"),
            file(2, "pkg/a.c", "c"),
            set(3, &[1, 2], &[]),
            file(4, &out, "o"),
            spawn(SpawnSpec {
                mnemonic: "CppCompile",
                inputs: 3,
                outputs: &[4],
                ..Default::default()
            }),
        ])
    }

    #[test]
    fn a_rename_into_a_directory_the_old_log_only_reads_is_found() {
        let d = diff(
            &reads_opt_header("k8-fastbuild"),
            &reads_opt_header("k8-opt"),
        )
        .unwrap();
        assert_eq!(
            (
                d.summary.compared,
                d.summary.configurations,
                d.summary.only_old,
                d.summary.only_new
            ),
            (1, 1, 0, 0)
        );
    }

    /// Old, when `old`: a tree in `k8-fastbuild-ST-1` holding `user_data`,
    /// read by User there, and one already in `k8-fastbuild` holding
    /// `tool_data`, read by Tool in the exec directory. New: one tree in
    /// `k8-fastbuild`, holding `d1`, read by both, User renamed with it.
    fn two_trees(old: bool, tool_data: &str, user_data: &str) -> Log {
        let mut e = vec![];
        let user_dir = if old {
            "k8-fastbuild-ST-1"
        } else {
            "k8-fastbuild"
        };
        e.push(file(1, "pkg/data.txt", if old { user_data } else { "d1" }));
        e.push(set(2, &[1], &[]));
        e.push(runfiles_tree(
            3,
            &format!("bazel-out/{user_dir}/bin/pkg/tool.runfiles"),
            2,
        ));
        e.push(set(4, &[3], &[]));
        let tool_inputs = if old {
            e.push(file(10, "pkg/other.txt", tool_data));
            e.push(set(11, &[10], &[]));
            e.push(runfiles_tree(
                12,
                "bazel-out/k8-fastbuild/bin/pkg/tool.runfiles",
                11,
            ));
            e.push(set(13, &[12], &[]));
            13
        } else {
            4
        };
        e.push(file(5, "bazel-out/k8-opt-exec-X/bin/pkg/s", "s"));
        e.push(spawn(SpawnSpec {
            mnemonic: "Tool",
            inputs: tool_inputs,
            outputs: &[5],
            ..Default::default()
        }));
        e.push(file(6, &format!("bazel-out/{user_dir}/bin/pkg/u"), "u"));
        e.push(spawn(SpawnSpec {
            mnemonic: "User",
            inputs: 4,
            outputs: &[6],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn each_spawn_s_tree_is_compared_with_the_one_it_read() {
        let d = diff(&two_trees(true, "d2", "d1"), &two_trees(false, "", "")).unwrap();
        let moved = |m: &str| {
            d.causes
                .iter()
                .chain(&d.invalidated)
                .find(|c| c.spawn.mnemonic == m)
        };
        // Tool's tree moved (other.txt went, data.txt came); User's did not.
        let tool = moved("Tool").expect("Tool read a tree whose contents moved");
        assert_eq!(
            tool.invalidated_by,
            ["bazel-out/k8-fastbuild/bin/pkg/tool.runfiles"]
        );
        let user = moved("User").expect("User moved with its directory's rename");
        assert_eq!(user.invalidated_by, ["bazel-out/k8-fastbuild"]);
        assert_eq!(d.summary.runfiles, 1);
        // Both trees moved: each is a node, told apart.
        let d = diff(&two_trees(true, "d2", "d9"), &two_trees(false, "", "")).unwrap();
        assert_eq!(d.summary.runfiles, 2);
        let user = d
            .invalidated
            .iter()
            .chain(&d.causes)
            .find(|c| c.spawn.mnemonic == "User")
            .unwrap();
        assert!(user.invalidated_by.iter().any(|k| k
            == "bazel-out/k8-fastbuild/bin/pkg/tool.runfiles (was bazel-out/k8-fastbuild-ST-1/bin/pkg/tool.runfiles)"));
    }

    /// Old, when `old`: User reads a tree in `k8-fastbuild-ST-1`; Tool
    /// reads that one and another already in `k8-fastbuild`, two old paths
    /// on one name in the new log's terms. New: one tree in `k8-fastbuild`.
    fn both_names(old: bool) -> Log {
        let mut e = vec![];
        let user_dir = if old {
            "k8-fastbuild-ST-1"
        } else {
            "k8-fastbuild"
        };
        e.push(file(1, "pkg/data.txt", "d1"));
        e.push(set(2, &[1], &[]));
        e.push(runfiles_tree(
            3,
            &format!("bazel-out/{user_dir}/bin/pkg/tool.runfiles"),
            2,
        ));
        e.push(set(4, &[3], &[]));
        let tool_inputs = if old {
            e.push(file(10, "pkg/other.txt", "d2"));
            e.push(set(11, &[10], &[]));
            e.push(runfiles_tree(
                12,
                "bazel-out/k8-fastbuild/bin/pkg/tool.runfiles",
                11,
            ));
            e.push(set(13, &[3, 12], &[]));
            13
        } else {
            4
        };
        e.push(file(5, "bazel-out/k8-opt-exec-X/bin/pkg/s", "s"));
        e.push(spawn(SpawnSpec {
            mnemonic: "Tool",
            inputs: tool_inputs,
            outputs: &[5],
            ..Default::default()
        }));
        e.push(file(6, &format!("bazel-out/{user_dir}/bin/pkg/u"), "u"));
        e.push(spawn(SpawnSpec {
            mnemonic: "User",
            inputs: 4,
            outputs: &[6],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn a_renamed_input_the_spawn_also_reads_under_its_new_name_keeps_its_old_one() {
        let mut seen = BTreeSet::new();
        for _ in 0..64 {
            let d = diff(&both_names(true), &both_names(false)).unwrap();
            let tool = d
                .causes
                .iter()
                .find(|c| c.spawn.mnemonic == "Tool")
                .unwrap();
            let inputs: Vec<(String, How)> = tool
                .inputs
                .iter()
                .map(|i| (i.path.clone(), i.change))
                .collect();
            seen.insert((d.summary.runfiles, format!("{inputs:?}")));
        }
        let seen: Vec<_> = seen.into_iter().collect();
        assert_eq!(seen.len(), 1, "{seen:?}");
        // The tree under the new name moved (other.txt -> data.txt); the one
        // under the old name, read no more, is removed.
        assert_eq!(seen[0].0, 1);
        assert!(
            seen[0]
                .1
                .contains("k8-fastbuild-ST-1/bin/pkg/tool.runfiles\", Removed"),
            "{seen:?}"
        );
    }

    /// Old, when `old`: Tool reads a tree in `k8-fastbuild-ST-1` holding
    /// `d0` and one in `k8-fastbuild` holding `d1`; User, keyed in ST-1,
    /// reads a source. New: Tool reads the `k8-fastbuild` tree alone.
    fn hidden(old: bool) -> Log {
        let mut e = vec![];
        let user_dir = if old {
            "k8-fastbuild-ST-1"
        } else {
            "k8-fastbuild"
        };
        e.push(file(20, "pkg/src.txt", "s"));
        e.push(set(21, &[20], &[]));
        e.push(file(1, "pkg/data.txt", "d1"));
        e.push(set(2, &[1], &[]));
        e.push(runfiles_tree(
            3,
            "bazel-out/k8-fastbuild/bin/pkg/tool.runfiles",
            2,
        ));
        let tool_inputs = if old {
            e.push(file(10, "pkg/data.txt", "d0"));
            e.push(set(11, &[10], &[]));
            e.push(runfiles_tree(
                12,
                "bazel-out/k8-fastbuild-ST-1/bin/pkg/tool.runfiles",
                11,
            ));
            e.push(set(13, &[12, 3], &[]));
            13
        } else {
            e.push(set(4, &[3], &[]));
            4
        };
        e.push(file(5, "bazel-out/k8-opt-exec-X/bin/pkg/s", "s"));
        e.push(spawn(SpawnSpec {
            mnemonic: "Tool",
            inputs: tool_inputs,
            outputs: &[5],
            ..Default::default()
        }));
        e.push(file(6, &format!("bazel-out/{user_dir}/bin/pkg/u"), "u"));
        e.push(spawn(SpawnSpec {
            mnemonic: "User",
            inputs: 21,
            outputs: &[6],
            ..Default::default()
        }));
        log(e)
    }

    #[test]
    fn a_tree_read_no_more_under_its_old_name_is_a_removed_input() {
        let d = diff(&hidden(true), &hidden(false)).unwrap();
        let tool = d
            .causes
            .iter()
            .find(|c| c.spawn.mnemonic == "Tool")
            .unwrap();
        let removed: Vec<&str> = tool
            .inputs
            .iter()
            .filter(|i| i.change == How::Removed)
            .map(|i| i.path.as_str())
            .collect();
        assert_eq!(
            removed,
            ["bazel-out/k8-fastbuild-ST-1/bin/pkg/tool.runfiles"]
        );
    }
}
