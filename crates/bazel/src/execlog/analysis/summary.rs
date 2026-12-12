//! One compact execution log described: how its spawns ran, what was served
//! from a cache, what can never be, and where the time went. What `aspect
//! execlog report` prints; [`spawns`] is the per-spawn listing `aspect
//! execlog list` prints.

use std::collections::BTreeMap;

use serde::Serialize;

use super::index::{Invocation, Log, Spawn, SpawnKind};

/// How many of the slowest spawns, and of each group's examples, to name.
const TOP: usize = 20;
const EXAMPLES: usize = 5;

#[derive(Debug, Serialize)]
pub struct Summary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation: Option<Invocation>,
    /// Entries read, of every kind.
    pub entries: u64,
    pub spawns: usize,
    /// Spawns whose result came from a cache rather than running.
    pub cache_hits: usize,
    /// Spawns that ran, locally or remotely.
    pub executed: usize,
    /// Spawns that exited non-zero.
    pub failed: usize,
    /// Spawns that ran more than once (a retried or flaky test).
    pub retried: usize,
    pub by_runner: Vec<RunnerCount>,
    pub by_mnemonic: Vec<MnemonicStats>,
    /// Spawns Bazel will never cache, or never cache remotely, or never run
    /// remotely, grouped by mnemonic: what holds a cache hit rate down.
    pub not_cacheable: Vec<Group>,
    pub not_remote_cacheable: Vec<Group>,
    pub not_remotable: Vec<Group>,
    pub slowest: Vec<SpawnRow>,
    pub failures: Vec<SpawnRow>,
}

#[derive(Debug, Serialize)]
pub struct RunnerCount {
    pub runner: String,
    pub count: usize,
    pub millis: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct MnemonicStats {
    pub mnemonic: String,
    pub count: usize,
    pub cache_hits: usize,
    pub executed: usize,
    pub millis: i64,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub mnemonic: String,
    pub count: usize,
    /// The first few targets, sorted.
    pub labels: Vec<String>,
}

/// One spawn, as `aspect execlog list` prints it.
#[derive(Debug, Serialize)]
pub struct SpawnRow {
    pub key: String,
    pub mnemonic: String,
    pub label: String,
    pub kind: SpawnKind,
    pub runner: String,
    pub cache_hit: bool,
    pub cacheable: bool,
    pub remote_cacheable: bool,
    pub remotable: bool,
    pub exit_code: i32,
    pub millis: i64,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_digest: Option<String>,
}

/// Whether `s` ran, as opposed to being served from a cache. A spawn that
/// is neither (no runner recorded) counts as neither.
fn executed(s: &Spawn) -> bool {
    !s.cache_hit && !s.runner.is_empty()
}

fn row(s: &Spawn) -> SpawnRow {
    SpawnRow {
        key: s.key.to_string(),
        mnemonic: s.mnemonic.to_string(),
        label: s.label.to_string(),
        kind: s.kind,
        runner: s.runner.to_string(),
        cache_hit: s.cache_hit,
        cacheable: s.cacheable,
        remote_cacheable: s.remote_cacheable,
        remotable: s.remotable,
        exit_code: s.exit_code,
        millis: s.total_millis,
        attempts: s.attempts,
        action_digest: s.digest.as_ref().map(|d| d.hash.to_string()),
    }
}

/// Every spawn of `log`, in the order Bazel recorded them; a retried spawn
/// keeps the place of its first attempt.
pub fn spawns(log: &Log) -> Vec<SpawnRow> {
    log.spawns.iter().map(row).collect()
}

/// Describe `log`.
pub fn summarize(log: &Log) -> Summary {
    let mut runners: BTreeMap<String, (usize, i64)> = BTreeMap::new();
    let mut mnemonics: BTreeMap<String, MnemonicStats> = BTreeMap::new();
    let mut not_cacheable: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut not_remote_cacheable: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut not_remotable: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let (mut cache_hits, mut ran, mut failed, mut retried) = (0, 0, 0, 0);
    for s in &log.spawns {
        let runner = if s.runner.is_empty() {
            "unknown".to_string()
        } else {
            s.runner.to_string()
        };
        let r = runners.entry(runner).or_default();
        r.0 += 1;
        r.1 += s.total_millis;
        let m = mnemonics
            .entry(s.mnemonic.to_string())
            .or_insert_with(|| MnemonicStats {
                mnemonic: s.mnemonic.to_string(),
                ..Default::default()
            });
        m.count += 1;
        m.millis += s.total_millis;
        if s.cache_hit {
            cache_hits += 1;
            m.cache_hits += 1;
        }
        if executed(s) {
            ran += 1;
            m.executed += 1;
        }
        if s.exit_code != 0 {
            failed += 1;
        }
        if s.attempts > 1 {
            retried += 1;
        }
        let label = || s.label.to_string();
        if !s.cacheable {
            not_cacheable
                .entry(s.mnemonic.to_string())
                .or_default()
                .push(label());
        } else if !s.remote_cacheable {
            not_remote_cacheable
                .entry(s.mnemonic.to_string())
                .or_default()
                .push(label());
        }
        if !s.remotable {
            not_remotable
                .entry(s.mnemonic.to_string())
                .or_default()
                .push(label());
        }
    }
    let mut by_runner: Vec<RunnerCount> = runners
        .into_iter()
        .map(|(runner, (count, millis))| RunnerCount {
            runner,
            count,
            millis,
        })
        .collect();
    by_runner.sort_by(|a, b| b.count.cmp(&a.count).then(a.runner.cmp(&b.runner)));
    let mut by_mnemonic: Vec<MnemonicStats> = mnemonics.into_values().collect();
    by_mnemonic.sort_by(|a, b| b.millis.cmp(&a.millis).then(b.count.cmp(&a.count)));

    let mut slowest: Vec<&Spawn> = log.spawns.iter().filter(|s| executed(s)).collect();
    slowest.sort_by(|a, b| b.total_millis.cmp(&a.total_millis).then(a.key.cmp(&b.key)));
    let failures = log
        .spawns
        .iter()
        .filter(|s| s.exit_code != 0)
        .take(TOP)
        .map(row)
        .collect();
    Summary {
        invocation: log.invocation.clone(),
        entries: log.entries,
        spawns: log.spawns.len(),
        cache_hits,
        executed: ran,
        failed,
        retried,
        by_runner,
        by_mnemonic,
        not_cacheable: groups(not_cacheable),
        not_remote_cacheable: groups(not_remote_cacheable),
        not_remotable: groups(not_remotable),
        slowest: slowest.into_iter().take(TOP).map(row).collect(),
        failures,
    }
}

fn groups(by: BTreeMap<String, Vec<String>>) -> Vec<Group> {
    let mut v: Vec<Group> = by
        .into_iter()
        .map(|(mnemonic, mut labels)| {
            let count = labels.len();
            labels.sort();
            labels.dedup();
            labels.truncate(EXAMPLES);
            Group {
                mnemonic,
                count,
                labels,
            }
        })
        .collect();
    v.sort_by(|a, b| b.count.cmp(&a.count).then(a.mnemonic.cmp(&b.mnemonic)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execlog::analysis::index::testing::*;

    fn summary() -> Summary {
        summarize(&Log::from_entries([
            invocation(),
            file(1, "a", "a"),
            spawn(SpawnSpec {
                outputs: &[1],
                runner: "disk cache hit",
                cache_hit: true,
                millis: 5,
                ..Default::default()
            }),
            file(2, "b", "b"),
            spawn(SpawnSpec {
                label: "//pkg:b",
                outputs: &[2],
                millis: 900,
                cacheable: false,
                ..Default::default()
            }),
            file(3, "c", "c"),
            spawn(SpawnSpec {
                label: "//pkg:c",
                mnemonic: "TestRunner",
                outputs: &[3],
                exit_code: 1,
                millis: 40,
                ..Default::default()
            }),
            spawn(SpawnSpec {
                label: "//pkg:c",
                mnemonic: "TestRunner",
                outputs: &[3],
                exit_code: 0,
                millis: 30,
                remotable: false,
                ..Default::default()
            }),
        ]))
    }

    #[test]
    fn counts_cache_hits_runs_failures_and_retries() {
        let s = summary();
        assert_eq!(
            (s.spawns, s.cache_hits, s.executed, s.failed, s.retried),
            (3, 1, 2, 0, 1)
        );
        let runners: Vec<_> = s
            .by_runner
            .iter()
            .map(|r| (r.runner.as_str(), r.count, r.millis))
            .collect();
        assert_eq!(
            runners,
            [("darwin-sandbox", 2, 930), ("disk cache hit", 1, 5)]
        );
        assert_eq!(s.by_mnemonic[0].mnemonic, "Genrule");
        assert_eq!(s.by_mnemonic[0].millis, 905);
    }

    #[test]
    fn groups_what_keeps_spawns_from_a_cache_or_a_remote_runner() {
        let s = summary();
        assert_eq!(s.not_cacheable.len(), 1);
        assert_eq!(s.not_cacheable[0].labels, ["//pkg:b"]);
        assert!(
            s.not_remote_cacheable.is_empty(),
            "not cacheable at all is not counted twice"
        );
        assert_eq!(s.not_remotable[0].mnemonic, "TestRunner");
    }

    #[test]
    fn the_slowest_are_the_spawns_that_ran() {
        let s = summary();
        let slowest: Vec<_> = s.slowest.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(slowest, ["b", "c"]);
        assert_eq!(s.slowest[1].attempts, 2);
    }
}
