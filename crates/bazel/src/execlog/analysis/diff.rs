//! Two compact execution logs compared: every spawn whose action key moved,
//! why it moved, and which moves are the causes rather than their effects.
//!
//! Spawns are paired by key (their primary output, see
//! [`super::index::Spawn::key`]). A pair whose fingerprints match is
//! unchanged and costs nothing more. Every other pair is compared on each
//! dimension of the action key: arguments, environment, platform,
//! attributes (timeout, cacheability, mnemonic, label), input files and
//! declared outputs, all of which are reported rather than the first. When
//! both logs carry the same action digest, the key did not move (the
//! visible differences were scrubbed), and only outputs and exit codes are
//! compared.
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
//! a path that moved: an output directory renamed by a configuration change
//! rewrites every command line that mentions it.
//!
//! A spawn whose key did not move but whose outputs did is
//! *nondeterministic*, and one whose exit code alone changed is *flaky*.
//! Both are causes: whatever read those outputs moved because of them. A
//! test's outputs (its XML report carries timings) are expected to differ,
//! so those are kept apart.
//!
//! Runfiles trees are compared once each, as nodes of their own, however
//! many spawns read them; a spawn whose runfiles tree moved is an effect of
//! that tree.
//!
//! A test's XML spawn runs `generate-xml.sh <test.log> <test.xml> <seconds>
//! <exit code>`: it is an effect of its test when the test moved, and an
//! expected difference when only those arguments did.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::index::{Content, Leaf, Log, Spawn, SpawnKind, Str, in_exec_config};

/// How two logs differ.
#[derive(Debug, Serialize)]
pub struct Diff {
    pub summary: Counts,
    /// The spawns whose change started in themselves, most invalidating
    /// first.
    pub causes: Vec<Change>,
    /// The spawns that moved only because something they read moved.
    pub invalidated: Vec<Change>,
    /// Test spawns whose outputs alone differ, as a test's XML report does on
    /// every run.
    pub expected: Vec<Change>,
    pub only_old: OneSided,
    pub only_new: OneSided,
}

#[derive(Debug, Default, Serialize)]
pub struct Counts {
    /// Spawns present in both logs.
    pub compared: usize,
    pub unchanged: usize,
    /// Compared spawns whose action key or outputs moved.
    pub changed: usize,
    pub causes: usize,
    pub invalidated: usize,
    pub nondeterministic: usize,
    pub flaky: usize,
    pub expected: usize,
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
    pub total: usize,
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
    let mut only_old = Vec::new();
    for (i, s) in old.spawns.iter().enumerate() {
        match new.by_key.get(&s.key) {
            Some(&j) => {
                counts.compared += 1;
                if s.fingerprint == new.spawns[j].fingerprint {
                    counts.unchanged += 1;
                } else {
                    pairs.push((i, j));
                }
            }
            None => only_old.push(i),
        }
    }
    let only_new: Vec<usize> = (0..new.spawns.len())
        .filter(|j| !old.by_key.contains_key(&new.spawns[*j].key))
        .collect();

    let mut nodes: Vec<Node> = Vec::with_capacity(pairs.len());
    for node in par_map(&pairs, |&(i, j)| compare(old, new, i, j)) {
        match node {
            Some(n) => nodes.push(n),
            None => counts.unchanged += 1,
        }
    }
    let trees: BTreeMap<Str, ()> = nodes
        .iter()
        .flat_map(|n| n.moved_trees.iter().cloned())
        .map(|t| (t, ()))
        .collect();
    let trees: Vec<Str> = trees.into_keys().collect();
    nodes.extend(
        par_map(&trees, |t| compare_runfiles(old, new, t))
            .into_iter()
            .flatten(),
    );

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
        let mut causes = Vec::new();
        for input in node.change.inputs.iter_mut() {
            let source = node.sources.get(input.path.as_str()).cloned();
            let lookup = source.as_deref().unwrap_or(input.path.as_str());
            let producer = if matches!(input.new.as_ref().map(|c| c.kind), Some("runfiles"))
                || matches!(input.old.as_ref().map(|c| c.kind), Some("runfiles"))
            {
                Some(input.path.clone())
            } else {
                producer_of(new, lookup).or_else(|| producer_of(old, lookup))
            };
            match producer.filter(|p| moved.contains_key(p) && *p != node.change.spawn.key) {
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
                node.change.verdict = Verdict::Nondeterministic;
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
                if !is_cause[c] && seen.insert(c) {
                    queue.push_back(nodes[c].change.spawn.key.as_str());
                }
            }
        }
        if seen.is_empty() {
            return None;
        }
        let mut by: BTreeMap<(String, bool), usize> = BTreeMap::new();
        for &c in &seen {
            let s = &nodes[c].change.spawn;
            *by.entry((display_mnemonic(s), s.as_tool)).or_default() += 1;
        }
        Some(Invalidates {
            total: seen.len(),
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
        if node.spawn {
            counts.changed += 1;
        }
        match change.verdict {
            Verdict::Nondeterministic if node.test => {
                counts.expected += 1;
                expected.push(change);
                continue;
            }
            Verdict::Nondeterministic => counts.nondeterministic += 1,
            Verdict::Flaky => counts.flaky += 1,
            _ => {}
        }
        if cause {
            change.invalidates = inv;
            causes.push(change);
        } else {
            invalidated.push(change);
        }
    }
    causes.extend(one_sided_causes);
    let weight = |c: &Change| c.invalidates.as_ref().map_or(0, |i| i.total);
    causes.sort_by(|a, b| {
        weight(b)
            .cmp(&weight(a))
            .then(a.spawn.key.cmp(&b.spawn.key))
    });
    invalidated.sort_by(|a, b| a.spawn.key.cmp(&b.spawn.key));
    expected.sort_by(|a, b| a.spawn.key.cmp(&b.spawn.key));
    counts.causes = causes.len();
    counts.invalidated = invalidated.len();
    counts.only_old = only_old.len();
    counts.only_new = only_new.len();
    Ok(Diff {
        summary: counts,
        causes,
        invalidated,
        expected,
        only_old: one_sided(old, &only_old),
        only_new: one_sided(new, &only_new),
    })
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

/// Compare spawn `i` of `old` with spawn `j` of `new`, which share a key and
/// whose fingerprints differ. None when nothing that differs is reportable:
/// arguments or inputs scrubbed from an action key both logs agree on, or
/// outputs listed in another order.
fn compare(old: &Log, new: &Log, i: usize, j: usize) -> Option<Node> {
    let (a, b) = (&old.spawns[i], &new.spawns[j]);
    let mut change = Change::new(spawn_ref(b), Verdict::Changed);
    let mut local = false;
    let mut moved_trees = Vec::new();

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
    local |= !change.attributes.is_empty();

    // The same action digest on both sides means the key did not move: what
    // differs was scrubbed from it.
    let same_key = matches!((&a.digest, &b.digest), (Some(x), Some(y)) if x == y);
    let mut changed_paths: (HashSet<Str>, HashSet<Str>) = (HashSet::new(), HashSet::new());
    if !same_key {
        change.env = env_changes(&a.env, &b.env);
        change.platform = map_changes(&a.platform, &b.platform);
        local |= !change.env.is_empty() || !change.platform.is_empty();
        if old.set_hash(a.input_set) != new.set_hash(b.input_set)
            || old.set_hash(a.tool_set) != new.set_hash(b.tool_set)
        {
            let tools: HashSet<Str> = old
                .tool_paths(a.tool_set)
                .into_iter()
                .chain(new.tool_paths(b.tool_set))
                .collect();
            let (before, after) = (old.inputs(a.input_set), new.inputs(b.input_set));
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

    let outputs = output_changes(&a.outputs, &b.outputs, &mut changed_paths);
    let declared_moved = outputs.iter().any(|o| o.change != How::Changed);
    local |= declared_moved;
    if a.args != b.args && !same_key {
        let args = args_change(&a.args, &b.args);
        local |= !explained(&args, &changed_paths);
        change.args = Some(args);
    }
    let key_moved = !change.attributes.is_empty()
        || !change.env.is_empty()
        || !change.platform.is_empty()
        || !change.inputs.is_empty()
        || change.args.is_some()
        || declared_moved;

    if !key_moved && a.digest != b.digest && !same_key {
        change.action_key = Some(Pair {
            old: a
                .digest
                .as_ref()
                .map_or(String::new(), |d| d.hash.to_string()),
            new: b
                .digest
                .as_ref()
                .map_or(String::new(), |d| d.hash.to_string()),
        });
        local = true;
    }
    if !key_moved && change.action_key.is_none() {
        // The same action, run twice: what it wrote, or how it ended, moved.
        if outputs.iter().any(|o| o.change == How::Changed) {
            change.verdict = Verdict::Nondeterministic;
            change.outputs = outputs;
            local = true;
        } else if a.exit_code != b.exit_code {
            change.verdict = Verdict::Flaky;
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
    })
}

/// Compare the runfiles tree at `path` across the logs, as a node of its
/// own. None when either log lacks it or nothing in it moved.
fn compare_runfiles(old: &Log, new: &Log, path: &Str) -> Option<Node> {
    let (a, b) = (old.runfiles_tree(path)?, new.runfiles_tree(path)?);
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
    let names_one = |arg: &str, side: &HashSet<Str>| side.iter().any(|p| arg.contains(&**p));
    let old = &args.old[args.prefix..args.old.len() - args.suffix];
    let new = &args.new[args.prefix..args.new.len() - args.suffix];
    old.iter().all(|a| names_one(a, &paths.0)) && new.iter().all(|a| names_one(a, &paths.1))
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
}
