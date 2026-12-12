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
//! runfiles tree moved is an effect of that tree.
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
    let trees: BTreeMap<Str, ()> = nodes
        .iter()
        .flat_map(|n| n.moved_trees.iter().cloned())
        .map(|t| (t, ()))
        .collect();
    let trees: Vec<Str> = trees.into_keys().collect();
    nodes.extend(
        par_map(&trees, |t| compare_runfiles(old, new, t, &renames))
            .into_iter()
            .flatten(),
    );

    // A runfiles tree whose input set was laid out another way, or moved to
    // another output directory, can hold the same files: flattening it is
    // what decides, so a tree that is no node of its own did not move.
    let tree_nodes: HashSet<String> = nodes
        .iter()
        .filter(|n| n.change.spawn.kind == Kind::Runfiles)
        .map(|n| n.change.spawn.key.clone())
        .collect();
    for node in nodes.iter_mut() {
        node.change
            .inputs
            .retain(|i| !is_runfiles(i) || tree_nodes.contains(&i.path));
        if node.spawn && !has_change(node) {
            match node.digests.take() {
                Some(keys) => {
                    node.change.action_key = Some(keys);
                    node.local = true;
                }
                None => node.gone = true,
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
            let producer = if is_runfiles(input) {
                Some(input.path.clone())
            } else {
                producer_of(new, lookup).or_else(|| producer_of(old, lookup))
            };
            let producer = producer
                .filter(|p| moved.contains_key(p) && *p != node.change.spawn.key)
                .or_else(|| written_for(&renames, &node.configs, input));
            match producer {
                Some(p) => {
                    input.produced_by = Some(p.clone());
                    causes.push(p);
                }
                None => node.local = true,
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
    warnings.extend(incremental(old, new, &only_new, "old", "new"));
    warnings.extend(incremental(new, old, &only_old, "new", "old"));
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
/// Bazel's action cache answered.
fn incremental(
    log: &Log,
    other: &Log,
    only_other: &[usize],
    name: &str,
    other_name: &str,
) -> Option<String> {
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
                .any(|(p, _)| read.contains(&**p))
        })
        .count();
    (missing > 0).then(|| {
        format!(
            "the {name} log reads the outputs of {missing} spawn{} it does not record, which the {other_name} log lists as its own: its build ran in a warm output base, where Bazel's action cache answered them; compare builds that started from a fresh output base",
            if missing == 1 { "" } else { "s" }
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
            gone: false,
        }
    }
}

/// The rename (its key) a file no spawn wrote moved with: Bazel wrote it
/// itself (a parameter file, a module map) in a directory that `configs`
/// renamed, and its size moved by a multiple of how much that directory's
/// name grew, as it does when the file only names paths under it.
fn written_for(renames: &Renames, configs: &[usize], input: &PathChange) -> Option<String> {
    let (dir, _) = config_of(&input.path)?;
    let r = *configs.iter().find(|&&r| renames.dirs[r].1 == dir)?;
    let size =
        |v: &Option<ContentView>| v.as_ref().filter(|c| c.kind == "file").and_then(|c| c.size);
    let (old, new) = (size(&input.old)?, size(&input.new)?);
    let (old_dir, new_dir) = &renames.dirs[r];
    let grew = new_dir.len() as i64 - old_dir.len() as i64;
    let moved = new - old;
    let fits = if grew == 0 {
        moved == 0
    } else {
        moved % grew == 0 && moved / grew > 0
    };
    fits.then(|| renames.key(r))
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
    let mut votes: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut candidates = Vec::new();
    for (rest, olds) in &old_by {
        if let ([i], Some([j])) = (olds.as_slice(), new_by.get(rest).map(Vec::as_slice)) {
            let a = config_of(&old.spawns[*i].key)
                .map(|(d, _)| d.to_string())
                .unwrap_or_default();
            let b = config_of(&new.spawns[*j].key)
                .map(|(d, _)| d.to_string())
                .unwrap_or_default();
            *votes.entry((a.clone(), b.clone())).or_default() += 1;
            candidates.push((*i, *j, a, b));
        }
    }
    let mut chosen: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for ((a, b), n) in votes {
        let best = chosen.entry(a).or_insert((b.clone(), 0));
        if n > best.1 {
            *best = (b, n);
        }
    }
    let renames = Renames {
        dirs: chosen
            .iter()
            .map(|(a, (b, _))| (a.clone(), b.clone()))
            .collect(),
    };
    let pairs = candidates
        .into_iter()
        .filter(|(_, _, a, b)| chosen.get(a).is_some_and(|(c, _)| c == b))
        .map(|(i, j, _, _)| (i, j))
        .collect();
    (pairs, renames)
}

fn is_runfiles(input: &PathChange) -> bool {
    input.old.as_ref().is_some_and(|c| c.kind == "runfiles")
        || input.new.as_ref().is_some_and(|c| c.kind == "runfiles")
}

/// Whether a spawn's node still records anything that moved.
fn has_change(node: &Node) -> bool {
    let c = &node.change;
    c.verdict != Verdict::Changed
        || c.args.is_some()
        || !c.env.is_empty()
        || !c.platform.is_empty()
        || !c.attributes.is_empty()
        || !c.inputs.is_empty()
        || !c.outputs.is_empty()
        || c.exit_code.is_some()
        || c.action_key.is_some()
        || !node.configs.is_empty()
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
    /// Runfiles trees among its inputs whose contents moved.
    moved_trees: Vec<Str>,
    /// For a runfiles member, the exec path of the artifact behind it.
    sources: HashMap<String, String>,
    /// The output directory renames (`Renames`) the spawn's paths took.
    configs: Vec<usize>,
    /// Its action digests, when both logs record them and they differ.
    digests: Option<Pair<String>>,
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
            let tools: HashSet<Str> = old
                .tool_paths(a.tool_set)
                .into_iter()
                .map(|p| renamed(renames, p, &mut used))
                .chain(new.tool_paths(b.tool_set))
                .collect();
            let before: HashMap<Str, Leaf> = old
                .inputs(a.input_set)
                .into_iter()
                .map(|(p, l)| (renamed(renames, p, &mut used), l))
                .collect();
            let after = new.inputs(b.input_set);
            change.inputs = path_changes(&before, &after, &tools, &mut changed_paths);
            for input in &change.inputs {
                if input.old.as_ref().is_some_and(|c| c.kind == "runfiles")
                    && input.new.as_ref().is_some_and(|c| c.kind == "runfiles")
                {
                    moved_trees.push(Str::from(input.path.as_str()));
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
    if !key_moved && !moved_dirs && change.action_key.is_none() {
        // The same action, run twice: how it ended, or what it wrote, moved.
        if a.exit_code != b.exit_code {
            change.verdict = Verdict::Flaky;
            change.outputs = outputs
                .into_iter()
                .filter(|o| o.change == How::Changed)
                .collect();
            local = true;
        } else if outputs.iter().any(|o| o.change == How::Changed) {
            change.verdict = Verdict::Nondeterministic;
            change.outputs = outputs;
            local = true;
        }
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

/// Compare the runfiles tree at `path` across the logs, as a node of its
/// own. None when either log lacks it or nothing in it moved.
fn compare_runfiles(old: &Log, new: &Log, path: &Str, renames: &Renames) -> Option<Node> {
    let old_path = renames.back(path).map_or_else(|| path.clone(), Str::from);
    let (a, b) = (old.runfiles_tree(&old_path)?, new.runfiles_tree(path)?);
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
            key: path.to_string(),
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
    fn a_file_bazel_wrote_naming_the_renamed_directory_moved_with_it() {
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
        // Two paths in the file, each two characters longer.
        let d = diff(&linked("k8-fastbuild", 100), &linked("k8-fastbuild-x", 104)).unwrap();
        assert_eq!((d.summary.causes, d.summary.invalidated), (0, 1));
        // A size the rename cannot account for is a change of its own.
        let d = diff(&linked("k8-fastbuild", 100), &linked("k8-fastbuild-x", 103)).unwrap();
        assert_eq!((d.summary.causes, d.summary.invalidated), (1, 0));
    }
}
