use super::*;
use serde_json::{Value, json};

/// The golden profiles: real ones from each Bazel release `regenerate.sh`
/// lists, in each of its variants, beside the summary each must give.
macro_rules! fixtures {
    ($($name:literal),* $(,)?) => {
        &[$(
            (
                $name,
                include_bytes!(concat!("testdata/", $name, ".profile.gz")) as &[u8],
                include_str!(concat!("testdata/", $name, ".summary.json")),
            ),
        )*]
    };
}

const FIXTURES: &[(&str, &[u8], &str)] = fixtures![
    "bazel_7_7_labels",
    "bazel_7_7_nolabels",
    "bazel_7_7_disk_cache",
    "bazel_7_7_slim",
    "bazel_7_7_remote_cache",
    "bazel_8_9_labels",
    "bazel_8_9_nolabels",
    "bazel_8_9_disk_cache",
    "bazel_8_9_slim",
    "bazel_8_9_remote_cache",
    "bazel_9_3_labels",
    "bazel_9_3_nolabels",
    "bazel_9_3_disk_cache",
    "bazel_9_3_slim",
    "bazel_9_3_remote_cache",
];

/// The options every fixture is summarized with: the `--jobs=4` it was
/// built with, and no deadline, so a slow machine cannot cut it.
fn fixture_options() -> Options {
    Options {
        jobs: Some(Jobs::count(4)),
        deadline: None,
        ..Options::default()
    }
}

fn summarize(bytes: &[u8], options: &Options) -> Result<Summary, Error> {
    from_reader(bytes, Path::new("test.profile"), options)
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .unwrap();
    out
}

/// Each golden profile gives its expected summary. Run with
/// `UPDATE_PROFILE_SNAPSHOTS=1` under cargo to rewrite them after
/// `regenerate.sh`.
#[test]
fn every_golden_profile_matches_its_snapshot() {
    let update = std::env::var_os("UPDATE_PROFILE_SNAPSHOTS").is_some();
    let mut stale = vec![];
    for (name, profile, expected) in FIXTURES {
        let summary = summarize(profile, &fixture_options()).unwrap();
        let got = serde_json::to_string_pretty(&summary).unwrap() + "\n";
        if update {
            let path = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
                .join("src/profile/testdata")
                .join(format!("{name}.summary.json"));
            std::fs::write(path, &got).unwrap();
        } else if got != *expected {
            stale.push(format!("{name}:\n{got}"));
        }
    }
    assert!(
        stale.is_empty(),
        "summaries differ from their snapshots (UPDATE_PROFILE_SNAPSHOTS=1 rewrites them):\n{}",
        stale.join("\n")
    );
}

/// What each fixture is for holds in its summary, so a regenerated fixture
/// that stops exercising its variant fails here, not silently in a
/// rewritten snapshot.
#[test]
fn every_golden_profile_shows_its_variant() {
    for (name, profile, _) in FIXTURES {
        let s = summarize(profile, &fixture_options()).unwrap();
        let version = &name["bazel_".len().."bazel_7_7".len()].replace('_', ".");
        assert!(
            s.bazel_version
                .as_deref()
                .unwrap()
                .starts_with(version.as_str()),
            "{name}: {:?}",
            s.bazel_version
        );
        assert!(s.complete, "{name}");
        assert!(s.build_id.is_some(), "{name}");
        assert_eq!(s.skymeld, Some(true), "{name}");
        let cached = name.ends_with("disk_cache") || name.ends_with("remote_cache");
        assert!(s.wall_ms.is_some(), "{name}");
        assert_eq!(s.phases[0].name, LAUNCH, "{name}");

        let cp = s.critical_path.as_ref().unwrap();
        assert!(
            cached || cp.ms > 3_000,
            "{name}: the chain of ten 0.3 s links"
        );
        let links = cp
            .steps
            .iter()
            .filter(|step| step.mnemonic.as_deref() == Some("FakeLink"))
            .count();
        assert_eq!(links, 10, "{name}: every link is joined to its action");
        // A build of cache hits can end before the counter's first sample.
        if let Some(p) = s.parallelism.as_ref() {
            assert_eq!((p.capacity, p.capacity_from.as_str()), (4, "jobs"));
            assert_eq!(p.series.len(), SERIES_POINTS);
        } else {
            assert!(cached, "{name}");
        }
        assert!(s.mnemonics.iter().any(|m| m.mnemonic == "FakeCompile"));
        assert!(s.slowest.iter().any(|a| a.critical), "{name}");

        let labelled = !name.ends_with("nolabels");
        assert_eq!(s.has_labels, labelled, "{name}");
        assert_eq!(
            cp.steps.iter().any(|step| step.label.is_some()),
            labelled,
            "{name}"
        );
        if cached {
            let c = s.classified.as_ref().unwrap();
            assert!(c.cache_hit >= 200, "{name}: {c:?}");
            assert!(s.remote.as_ref().unwrap().check_ms > 0, "{name}");
            assert!(s.sandbox.is_none(), "{name}: nothing ran");
        } else {
            // A slim profile merges most short actions away.
            let sandboxed = if name.ends_with("slim") { 10 } else { 200 };
            let sandbox = s.sandbox.as_ref().unwrap();
            assert!(sandbox.actions >= sandboxed, "{name}: {sandbox:?}");
            assert!(sandbox.overhead_ratio.is_some(), "{name}");
            assert!(s.remote.is_none(), "{name}");
        }
        assert_eq!(s.slimmed, name.ends_with("slim"), "{name}");
    }
}

/// Bazel 9.3 from a remote cache writes some `Remote.download` rows inside
/// a `remote output download` one on the same thread: download time counts
/// each outer row, and an inner one only outside them.
#[test]
fn a_real_download_inside_its_outer_row_counts_once() {
    let (_, profile, _) = FIXTURES
        .iter()
        .find(|(name, _, _)| *name == "bazel_9_3_remote_cache")
        .unwrap();
    let json: Value = serde_json::from_slice(&gunzip(profile)).unwrap();
    let rows: Vec<(&str, i64, i64, i64)> = json["traceEvents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["ph"] == "X")
        .filter_map(|e| {
            let name = e["name"].as_str()?;
            let kind = match (e["cat"].as_str(), name) {
                (Some("remote output download"), _) => "outer",
                (_, "Remote.download") => "inner",
                _ => return None,
            };
            Some((
                kind,
                e["tid"].as_i64()?,
                e["ts"].as_i64()?,
                e["dur"].as_i64()?,
            ))
        })
        .collect();
    let outer: Vec<_> = rows.iter().filter(|r| r.0 == "outer").collect();
    assert!(!outer.is_empty(), "the fixture has outer rows");
    let inside = |r: &&(&str, i64, i64, i64)| {
        outer
            .iter()
            .any(|o| o.1 == r.1 && o.2 <= r.2 && r.2 + r.3 <= o.2 + o.3)
    };
    let inner: Vec<_> = rows.iter().filter(|r| r.0 == "inner").collect();
    assert!(
        inner.iter().any(inside),
        "some inner row sits in an outer one"
    );
    let us: i64 = outer.iter().map(|o| o.3).sum::<i64>()
        + inner
            .iter()
            .filter(|r| !inside(r))
            .map(|r| r.3)
            .sum::<i64>();
    let s = summarize(profile, &fixture_options()).unwrap();
    assert_eq!(s.time.unwrap().download_ms, ms(us));
}

#[test]
fn a_plain_json_profile_reads_as_its_gzipped_one_does() {
    let (_, profile, _) = FIXTURES[0];
    assert_eq!(
        summarize(&gunzip(profile), &fixture_options()).unwrap(),
        summarize(profile, &fixture_options()).unwrap(),
    );
}

#[test]
fn a_summary_round_trips_through_json() {
    let (_, profile, _) = FIXTURES[0];
    let s = summarize(profile, &fixture_options()).unwrap();
    let back: Summary = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    assert_eq!(back, s);
    let partial: Summary = serde_json::from_value(json!({"wall_ms": 5})).unwrap();
    assert_eq!(
        partial.wall_ms,
        Some(5),
        "fields left out take their defaults"
    );
}

/// A profile that ends inside its events (an interrupted build's, a crashed
/// server's) is summarized as far as it goes, gzipped or not, and says so;
/// one that ends before them is an error saying so.
#[test]
fn a_truncated_profile_is_summarized_as_far_as_it_goes() {
    let (_, profile, _) = FIXTURES[0];
    let json = gunzip(profile);
    for (what, cut) in [
        ("gzipped", &profile[..profile.len() / 2]),
        ("plain", &json[..json.len() / 2]),
    ] {
        let s = summarize(cut, &fixture_options()).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(
            (s.complete, s.cut.as_deref()),
            (false, Some("truncated")),
            "{what}"
        );
        assert!(
            s.actions.is_some_and(|n| n > 0),
            "{what}: what was read is kept"
        );
    }

    let err = summarize(&json[..40], &fixture_options()).unwrap_err();
    assert!(matches!(err, Error::Truncated(..)), "{err}");
    assert!(err.to_string().contains("cut short"), "{err}");
}

#[test]
fn input_that_is_not_a_profile_is_an_error_naming_it() {
    let cases: &[(&[u8], &str)] = &[
        (
            b"\x00\x01\x02 not a profile",
            "neither gzip nor a JSON object",
        ),
        (b"", "empty"),
        (b"[1, 2]", "neither gzip nor a JSON object"),
        (b"{\"otherData\": {}}", "no traceEvents"),
        (
            b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03\xff\xff\xff\xff garbage",
            "the gzip stream is corrupt",
        ),
    ];
    for (bytes, says) in cases {
        let err = summarize(bytes, &fixture_options()).unwrap_err();
        assert!(matches!(err, Error::NotAProfile(..)), "{bytes:?}: {err}");
        let message = err.to_string();
        assert!(message.contains("test.profile"), "{message}");
        assert!(message.contains(says), "{bytes:?}: {message}");
    }
    let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    std::io::Write::write_all(&mut gz, b"plain text").unwrap();
    let err = summarize(&gz.finish().unwrap(), &fixture_options()).unwrap_err();
    assert!(
        err.to_string()
            .contains("its gzip content is not a JSON object"),
        "{err}"
    );
}

#[test]
fn a_file_too_large_or_not_regular_is_refused_unread() {
    let dir = tempfile::tempdir().unwrap();
    let err = read(dir.path(), &Options::default()).unwrap_err();
    assert!(matches!(err, Error::NotRegular(_)), "{err}");

    let path = dir.path().join("p.gz");
    std::fs::write(&path, FIXTURES[0].1).unwrap();
    let small = Options {
        max_bytes: 100,
        ..fixture_options()
    };
    let err = read(&path, &small).unwrap_err();
    assert!(matches!(err, Error::TooLarge { .. }), "{err}");
    assert!(err.to_string().contains("over the 100-byte limit"), "{err}");
    assert!(read(&path, &fixture_options()).is_ok());
}

#[test]
fn a_pass_past_its_deadline_is_cut_and_says_so() {
    let (_, profile, _) = FIXTURES[0];
    let options = Options {
        deadline: Some(Duration::ZERO),
        ..fixture_options()
    };
    let s = summarize(profile, &options).unwrap();
    assert_eq!(s.cut.as_deref(), Some("deadline"));
    assert!(!s.complete);
    assert!(
        s.critical_path.is_none(),
        "the critical path comes last, after the cut"
    );
}

/// A profile of the given events, in the order given.
fn profile(events: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "otherData": {"bazel_version": "release 9.3.3", "build_id": "b", "output_base": "/ob"},
        "traceEvents": events,
    }))
    .unwrap()
}

fn x(cat: &str, name: &str, ts: i64, dur: i64, tid: i64) -> Value {
    json!({"cat": cat, "name": name, "ph": "X", "ts": ts, "dur": dur, "pid": 1, "tid": tid})
}

fn action(name: &str, mnemonic: &str, ts: i64, dur: i64, tid: i64) -> Value {
    let mut a = x("action processing", name, ts, dur, tid);
    a["args"] = json!({"mnemonic": mnemonic});
    a
}

fn marker(name: &str, ts: i64) -> Value {
    json!({"cat": "build phase marker", "name": name, "ph": "i", "ts": ts, "pid": 1, "tid": 1})
}

fn finishing(ts: i64) -> Value {
    json!({"cat": "general information", "name": "Finishing", "ph": "i", "ts": ts, "pid": 1, "tid": 1})
}

fn critical(name: &str, ts: i64, dur: i64) -> Value {
    json!({"cat": "critical path component", "name": format!("action '{name}'"), "ph": "X",
           "ts": ts, "dur": dur, "pid": 1, "tid": 0, "args": {"tid": 1}})
}

fn counter(ts: i64, actions: f64) -> Value {
    json!({"name": "action count", "ph": "C", "ts": ts, "pid": 1, "tid": 1, "args": {"action": actions}})
}

fn summary_of(events: Vec<Value>) -> Summary {
    summarize(&profile(events), &fixture_options()).unwrap()
}

#[test]
fn an_inner_row_counts_only_outside_its_outer_one() {
    let s = summary_of(vec![
        x("remote output download", "download outputs", 100, 50_000, 7),
        x("general information", "Remote.download", 1_000, 40_000, 7),
        x("general information", "Remote.download", 60_000, 10_000, 7),
        x(
            "general information",
            "sandbox.createFileSystem",
            80_000,
            5_000,
            7,
        ),
        x("general information", "subprocess.run", 85_000, 10_000, 7),
        action("Compiling a", "CppCompile", 0, 100_000, 7),
    ]);
    let t = s.time.unwrap();
    assert_eq!(t.download_ms, 60, "50 ms outer + 10 ms inner outside it");
    assert_eq!((t.sandbox_setup_ms, t.local_ms), (5, 10));
    assert_eq!(s.classified.unwrap().local, 1);
    let sandbox = s.sandbox.unwrap();
    assert_eq!((sandbox.actions, sandbox.run_ms), (1, 10));
    assert_eq!(sandbox.overhead_ratio, Some(0.5));
}

#[test]
fn overlapping_actions_on_one_thread_each_claim_their_own_children() {
    // Async execution: B starts inside A's span and ends first; A's child
    // arrives before B and must still be A's.
    let s = summary_of(vec![
        x("general information", "subprocess.run", 0, 10_000, 3),
        x("general information", "subprocess.run", 30_000, 5_000, 3),
        action("B", "Genrule", 25_000, 15_000, 3),
        action("A", "Genrule", 0, 100_000, 3),
    ]);
    let slowest = s.slowest;
    assert_eq!(slowest[0].description, "A");
    assert_eq!(slowest[0].breakdown.local_ms, 10);
    assert_eq!(slowest[1].breakdown.local_ms, 5);
}

#[test]
fn a_critical_step_joins_the_action_with_its_description_and_start() {
    let s = summary_of(vec![
        marker("Initialize command", 0),
        marker(SKYMELD_PHASE, 1_000),
        action("Linking x", "CppLink", 10_000, 5_000, 4),
        x("general information", "subprocess.run", 50_000, 8_000, 5),
        action("Linking x", "CppLink", 50_000, 9_000, 5),
        action("Compiling y", "CppCompile", 40_000, 9_000, 6),
        marker(COMPLETE_PHASE, 100_000),
        finishing(101_000),
        // Bazel 7 starts a step before its action: the wait for it counts.
        critical("Compiling y", 30_000, 20_000),
        critical("Linking x", 50_200, 9_000),
    ]);
    let cp = s.critical_path.unwrap();
    assert_eq!(cp.ms, 29);
    assert_eq!(cp.steps[0].mnemonic.as_deref(), Some("CppCompile"));
    let link = &cp.steps[1];
    assert_eq!(link.mnemonic.as_deref(), Some("CppLink"));
    assert_eq!(
        link.breakdown.unwrap().local_ms,
        8,
        "the second Linking x, not the first"
    );
    assert_eq!(cp.share_of_execution, Some(round3(29.0 / 90.0)));
    let critical: Vec<&str> = s
        .slowest
        .iter()
        .filter(|a| a.critical)
        .map(|a| a.description.as_str())
        .collect();
    assert_eq!(critical.len(), 2, "{critical:?}");
}

#[test]
fn absent_events_leave_their_fields_none() {
    let s = summary_of(vec![marker("Initialize command", 0)]);
    assert!(!s.complete, "no Finishing");
    assert_eq!(s.wall_ms, None);
    assert_eq!(s.actions, None);
    assert!(s.critical_path.is_none() && s.time.is_none() && s.classified.is_none());
    assert!(s.remote.is_none() && s.sandbox.is_none() && s.gc.is_none());
    assert!(s.memory.is_none() && s.parallelism.is_none() && s.cpu.is_none());
    assert!(s.repositories.is_none());
    assert_eq!(
        s.phases[0].ms, None,
        "the last phase of an unfinished profile"
    );
}

#[test]
fn a_long_stretch_under_capacity_is_a_low_window() {
    let mut events = vec![
        json!({"cat": "build phase marker", "name": LAUNCH, "ph": "X", "ts": -1_000, "dur": 1_000, "pid": 1, "tid": 1}),
        marker("Initialize command", 0),
        marker(EXECUTION_PHASE, 0),
        marker(COMPLETE_PHASE, 20_000_000),
        finishing(20_000_000),
        action("Genrule slow", "Genrule", 2_000_000, 9_000_000, 9),
        action("Genrule edge", "Genrule", 1_000_000, 1_500_000, 8),
    ];
    // Full for 2 s, one action for 10 s, full again.
    for i in 0..100 {
        let ts = i * 200_000;
        let busy = if (2_000_000..12_000_000).contains(&ts) {
            1.0
        } else {
            4.0
        };
        events.push(counter(ts, busy));
    }
    let p = summary_of(events).parallelism.unwrap();
    assert_eq!(p.low_windows.len(), 1, "{p:?}");
    let w = &p.low_windows[0];
    assert_eq!((w.start_ms, w.ms, w.mean_actions), (2_001, 10_000, 1.0));
    assert_eq!(w.est_gain_pct, round3(100.0 * (10.0 - 2.5) / 20.001));
    let actions: Vec<(&str, i64, u64, u64)> = w
        .actions
        .iter()
        .map(|a| (a.description.as_str(), a.start_ms, a.ms, a.overlap_ms))
        .collect();
    assert_eq!(
        actions,
        [
            ("Genrule slow", 2_001, 9_000, 9_000),
            ("Genrule edge", 1_001, 1_500, 500)
        ],
        "each with when it started and how much of the window it ran for"
    );
    assert_eq!(p.utilization, round3(p.mean_actions / 4.0));
}

/// Bazel writes the `action count` counter as `args: {}` while no action
/// runs: those samples are 0, so an idle stretch lowers the mean and is a
/// low window.
#[test]
fn an_empty_action_count_sample_is_none_running() {
    let mut events = vec![
        json!({"cat": "build phase marker", "name": LAUNCH, "ph": "X", "ts": -1_000, "dur": 1_000, "pid": 1, "tid": 1}),
        marker("Initialize command", 0),
        marker(EXECUTION_PHASE, 0),
        marker(COMPLETE_PHASE, 20_000_000),
        finishing(20_000_000),
    ];
    // Full for 2 s, nothing running for 10 s, full again.
    for i in 0..100 {
        let ts = i * 200_000;
        events.push(if (2_000_000..12_000_000).contains(&ts) {
            json!({"name": "action count", "ph": "C", "ts": ts, "pid": 1, "tid": 1, "args": {}})
        } else {
            counter(ts, 4.0)
        });
    }
    let p = summary_of(events).parallelism.unwrap();
    assert_eq!(p.mean_actions, 2.0, "{p:?}");
    assert_eq!(p.low_windows.len(), 1, "{p:?}");
    let w = &p.low_windows[0];
    assert_eq!((w.start_ms, w.ms, w.mean_actions), (2_001, 10_000, 0.0));
}

/// A capacity from the host's cores (`--jobs=auto`, `HOST_CPUS`) says so,
/// as one the user chose says `jobs`.
#[test]
fn a_host_derived_jobs_value_is_the_host_cores() {
    let (_, profile, _) = FIXTURES[0];
    let bytes = gunzip(profile);
    for (jobs, from) in [
        (Jobs::count(4), "jobs"),
        (jobs_capacity("HOST_CPUS*.5").unwrap(), "host_cores"),
    ] {
        let options = Options {
            jobs: Some(jobs),
            ..fixture_options()
        };
        let p = summarize(&bytes, &options).unwrap().parallelism.unwrap();
        assert_eq!((p.capacity, p.capacity_from.as_str()), (jobs.count, from));
    }
}

#[test]
fn a_jobs_value_reads_as_bazel_reads_it() {
    let cores = std::thread::available_parallelism().unwrap().get() as u32;
    let host = |count| Jobs {
        count,
        from_host: true,
    };
    assert_eq!(jobs_capacity("8"), Some(Jobs::count(8)));
    assert_eq!(jobs_capacity("auto"), Some(host(cores)));
    assert_eq!(jobs_capacity("HOST_CPUS"), Some(host(cores)));
    assert_eq!(jobs_capacity("HOST_CPUS*2"), Some(host(cores * 2)));
    assert_eq!(
        jobs_capacity("HOST_CPUS*.5"),
        Some(host((cores / 2).max(1)))
    );
    assert_eq!(
        jobs_capacity(&format!("HOST_CPUS-{}", cores + 5)),
        Some(host(1)),
        "at least one"
    );
    for unknown in ["0", "HOST_RAM*.5", "HOST_CPUS/2", "HOST_CPUS*x", "lots"] {
        assert_eq!(jobs_capacity(unknown), None, "{unknown}");
    }
}

#[test]
fn merged_rows_mark_a_slim_profile() {
    assert!(merged_row("12x subprocess.run"));
    assert!(merged_row("merged 3 events"));
    assert!(!merged_row("x86 compile"));
    assert!(!merged_row("12 things"));
}

#[test]
fn kept_text_hides_url_logins_and_is_bounded() {
    let kept_text_ = |s: &str| kept_text(s, &[]);
    assert_eq!(
        kept_text_("fetch https://u:p@host/x?token=t"),
        "fetch https://<REDACTED>@host/x?token=<REDACTED>"
    );
    assert_eq!(
        kept_text_(&"é".repeat(MAX_TEXT * 2)).chars().count(),
        MAX_TEXT
    );
    let split = format!(
        "{} https://user:hunter2secret@host/x",
        "a".repeat(MAX_TEXT - 24)
    );
    assert!(
        !kept_text_(&split).contains("hunter2"),
        "a login the cut splits is hidden: {}",
        kept_text_(&split)
    );
    let secret = "otHdr7654321".to_string();
    let straddling = format!("{}{secret}", "a".repeat(MAX_TEXT - 6));
    let kept = kept_text(&straddling, std::slice::from_ref(&secret));
    assert!(
        !kept.contains("otHdr7"),
        "a secret the cut splits is hidden: {kept}"
    );
}

/// A synthetic profile of `actions` actions, generated as it is read, so
/// neither the test nor the parser holds it whole.
struct Synthetic {
    actions: u64,
    next: u64,
    buf: Vec<u8>,
    at: usize,
    done: bool,
}

impl Synthetic {
    fn new(actions: u64) -> Self {
        let mut buf = vec![];
        buf.extend_from_slice(
            br#"{"otherData":{"bazel_version":"release 9.3.3","build_id":"stress"},"traceEvents":["#,
        );
        buf.extend_from_slice(
            br#"{"cat":"build phase marker","name":"Launch Blaze","ph":"X","ts":-1000,"dur":1000,"pid":1,"tid":1},"#,
        );
        buf.extend_from_slice(
            br#"{"cat":"build phase marker","name":"Load, analyze dependencies and build artifacts","ph":"i","ts":0,"pid":1,"tid":1}"#,
        );
        Self {
            actions,
            next: 0,
            buf,
            at: 0,
            done: false,
        }
    }

    fn refill(&mut self) {
        use std::io::Write;
        self.buf.clear();
        self.at = 0;
        let end = (self.next + 1_000).min(self.actions);
        while self.next < end {
            let i = self.next;
            let (tid, ts) = (1_000 + i % 64, i as i64 * 100);
            if i.is_multiple_of(8) {
                write!(
                    self.buf,
                    r#",{{"cat":"general information","name":"subprocess.run","ph":"X","ts":{ts},"dur":50,"pid":1,"tid":{tid}}}"#
                )
                .unwrap();
            }
            write!(
                self.buf,
                r#",{{"cat":"action processing","name":"Compiling src/f{i}.c","ph":"X","ts":{ts},"dur":{dur},"pid":1,"tid":{tid},"out":"bazel-out/f{i}.o","args":{{"mnemonic":"M{m}","target":"//pkg{t}:t"}}}}"#,
                dur = 60 + i % 1_000,
                m = i % 40,
                t = i % 10_000,
            )
            .unwrap();
            if i.is_multiple_of(1_000) {
                write!(
                    self.buf,
                    r#",{{"name":"action count","ph":"C","ts":{ts},"pid":1,"tid":1,"args":{{"action":3.0}}}}"#
                )
                .unwrap();
            }
            self.next += 1;
        }
        if self.next == self.actions && !self.done {
            let end = self.actions as i64 * 100 + 10_000;
            for step in 0..200 {
                let i = step * (self.actions / 200).max(1);
                write!(
                    self.buf,
                    r#",{{"cat":"critical path component","name":"action 'Compiling src/f{i}.c'","ph":"X","ts":{},"dur":60,"pid":1,"tid":0}}"#,
                    i as i64 * 100,
                )
                .unwrap();
            }
            write!(
                self.buf,
                r#",{{"cat":"general information","name":"Finishing","ph":"i","ts":{end},"pid":1,"tid":1}}]}}"#
            )
            .unwrap();
            self.done = true;
        }
    }
}

impl Read for Synthetic {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at == self.buf.len() {
            if self.done {
                return Ok(0);
            }
            self.refill();
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// A million actions summarize without a panic, and everything the pass
/// holds stays within its caps: the action index, the pending children,
/// the interned strings and the kept actions.
#[test]
fn a_million_actions_stay_within_the_caps() {
    let actions = 1_000_000;
    let mut s = Summarizer::new(&Options {
        jobs: Some(Jobs::count(8)),
        deadline: None,
        ..Options::default()
    });
    parse(Synthetic::new(actions), &mut s).unwrap();
    assert_eq!(s.actions, actions);
    assert!(s.index.len() <= MAX_INDEXED_ACTIONS);
    assert!(s.pending.values().all(|p| p.len() <= MAX_PENDING));
    assert_eq!(
        s.strings.names.len(),
        40 + 10_000,
        "mnemonics and labels, each once"
    );
    assert!(s.longest.heap.len() <= LONGEST_KEPT);
    assert_eq!(std::mem::size_of::<Indexed>(), 64);
    let summary = s.finish();
    assert!(summary.complete);
    let cp = summary.critical_path.as_ref().unwrap();
    assert_eq!((cp.steps.len(), cp.steps_omitted), (MAX_STEPS, 150));
    assert!(cp.steps.iter().all(|step| step.mnemonic.is_some()));
    let kept_end = cp.steps.last().map(|step| step.start_ms + step.ms as i64);
    assert!(
        cp.end_ms > kept_end,
        "the path ends with its last step, past those kept: {:?} against {kept_end:?}",
        cp.end_ms
    );
    assert_eq!(summary.slowest.len(), MAX_SLOWEST);
    assert_eq!(summary.mnemonics.len(), MAX_MNEMONICS);
    assert!(serde_json::to_vec(&summary).unwrap().len() < 32 << 10);
}

/// A secret value is scrubbed from every string of a summary, however
/// deep; nothing to scrub leaves it as it was.
#[test]
fn a_scrubbed_summary_holds_no_secret_value() {
    let profile = Summary {
        critical_path: Some(CriticalPath {
            steps: vec![Step {
                description: "Fetching https://host/x?k=hunter22".into(),
                label: Some("//a:hunter22".into()),
                ..Default::default()
            }],
            ..Default::default()
        }),
        repositories: Some(Repositories {
            slowest: vec![Fetch {
                name: "@hunter22".into(),
                ms: 1,
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let kept = profile.scrubbed(&["hunter22".into()]).unwrap();
    let json = serde_json::to_string(&kept).unwrap();
    assert!(!json.contains("hunter22"), "{json}");
    assert_eq!(
        kept.critical_path.unwrap().steps[0].label.as_deref(),
        Some("//a:<REDACTED>")
    );
    assert_eq!(
        profile.scrubbed(&[]),
        Some(profile.clone()),
        "nothing to scrub"
    );
}

/// A repository's downloads count for the repository function call around
/// them on their thread, named as its fetch is (a WORKSPACE repository's
/// `//external:` call too); a `local:` call (a command the rule ran) and a
/// call on another thread claim none, and the download wall time counts
/// overlapping downloads once.
#[test]
fn downloads_count_for_the_repository_call_around_them() {
    let fetch = "Fetching repository";
    let call = "Starlark repository function call";
    let builtin = "Starlark builtin function call";
    let events = vec![
        x(builtin, "download_and_extract", 1_000, 4_000_000, 7),
        x(builtin, "download", 5_000_000, 1_000_000, 7),
        x(call, "local: /usr/bin/true", 6_100_000, 10, 7),
        x(call, "//:rules_java+", 0, 7_000_000, 7),
        x(builtin, "download", 2_000_000, 2_000_000, 8),
        x(call, "rules_go+", 0, 9_000_000, 9),
        x(call, "platforms", 0, 5_000_000, 8),
        x(builtin, "download", 1_000_000, 500_000, 11),
        x(call, "//external:skylib_tgz", 0, 2_000_000, 11),
        x(fetch, "@@rules_java+", 0, 7_000_000, 1),
        x(builtin, "execute", 0, 9_000_000, 10),
    ];
    let r = summarize(&profile(events), &Options::default())
        .unwrap()
        .repositories
        .unwrap();
    let got: Vec<(&str, u64, bool)> = r
        .slowest_downloads
        .iter()
        .map(|f| (f.name.as_str(), f.ms, f.workspace))
        .collect();
    assert_eq!(
        got,
        [
            ("@@rules_java+", 5_000, false),
            ("@@platforms", 2_000, false),
            ("@@skylib_tgz", 500, true)
        ],
        "a call on another thread (`@@rules_go+`) claims none"
    );
    assert_eq!(r.download_ms, 5_000, "{r:?}");
}

/// A window keeps the actions that held it most: one that ran through it
/// beats longer ones that only touch its edge.
#[test]
fn a_window_keeps_the_actions_that_held_it() {
    let mut events = vec![
        json!({"cat": "build phase marker", "name": LAUNCH, "ph": "X", "ts": -1_000, "dur": 1_000, "pid": 1, "tid": 1}),
        marker("Initialize command", 0),
        marker(EXECUTION_PHASE, 0),
        marker(COMPLETE_PHASE, 20_000_000),
        finishing(20_000_000),
        action("Genrule holder", "Genrule", 2_000_000, 9_000_000, 9),
    ];
    for i in 0..MAX_WINDOW_ACTIONS as i64 + 1 {
        events.push(action(
            &format!("Genrule edge {i}"),
            "Genrule",
            -8_000_000,
            10_500_000,
            20 + i,
        ));
    }
    for i in 0..100 {
        let ts = i * 200_000;
        let busy = if (2_000_000..12_000_000).contains(&ts) {
            1.0
        } else {
            4.0
        };
        events.push(counter(ts, busy));
    }
    let p = summary_of(events).parallelism.unwrap();
    let w = &p.low_windows[0];
    assert_eq!(w.actions.len(), MAX_WINDOW_ACTIONS, "{w:?}");
    assert_eq!(w.actions[0].description, "Genrule holder", "{w:?}");
}

/// A window action's time alone counts every action beside it, those past
/// the window's kept few too: a long test beside a chain of eight short
/// actions ran alone only for what the chain left.
#[test]
fn a_window_action_runs_alone_only_where_nothing_is_beside_it() {
    let mut events = vec![
        json!({"cat": "build phase marker", "name": LAUNCH, "ph": "X", "ts": -1_000, "dur": 1_000, "pid": 1, "tid": 1}),
        marker("Initialize command", 0),
        marker(EXECUTION_PHASE, 0),
        marker(COMPLETE_PHASE, 80_000_000),
        finishing(80_000_000),
        action("TestRunner long", "TestRunner", 2_000_000, 70_000_000, 9),
    ];
    for i in 0..8 {
        events.push(action(
            &format!("Genrule step {i}"),
            "Genrule",
            4_000_000 + i * 8_000_000,
            8_000_000,
            10,
        ));
    }
    for i in 0..400 {
        let ts = i * 200_000;
        let busy = if (2_000_000..72_000_000).contains(&ts) {
            2.0
        } else {
            4.0
        };
        events.push(counter(ts, busy));
    }
    let p = summary_of(events).parallelism.unwrap();
    let w = &p.low_windows[0];
    assert_eq!(
        w.actions.len(),
        MAX_WINDOW_ACTIONS,
        "fewer kept than ran beside it: {w:?}"
    );
    let long = w
        .actions
        .iter()
        .find(|a| a.description == "TestRunner long")
        .unwrap();
    assert_eq!(long.alone_ms, Some(long.overlap_ms - 64_000), "{long:?}");
}

/// Neighbours that overlap each other cover their time once.
#[test]
fn overlapping_neighbours_cover_their_time_once() {
    let spans = [(0, 10, 1, 0), (5, 15, 2, 5), (12, 14, 3, 12), (0, 20, 9, 0)];
    assert_eq!(alone_us(&spans, (9, 0), 0, 20), 5, "15 of 20 covered");
}

/// Past a full index, an action the index lacks may run beside a window's:
/// its time alone there is unknown, not the whole of its overlap.
#[test]
fn a_window_past_a_full_index_has_no_time_alone() {
    let mut events = vec![
        json!({"cat": "build phase marker", "name": LAUNCH, "ph": "X", "ts": -1_000, "dur": 1_000, "pid": 1, "tid": 1}),
        marker("Initialize command", 0),
        marker(EXECUTION_PHASE, 0),
        marker(COMPLETE_PHASE, 80_000_000),
        finishing(80_000_000),
    ];
    for i in 0..3 {
        events.push(action(
            &format!("Genrule early {i}"),
            "Genrule",
            0,
            1_000_000,
            20 + i,
        ));
    }
    for i in 0..3 {
        events.push(action(
            &format!("Genrule long {i}"),
            "Genrule",
            2_000_000,
            70_000_000,
            30 + i,
        ));
    }
    for i in 0..400 {
        let ts = i * 200_000;
        let busy = if (2_000_000..72_000_000).contains(&ts) {
            3.0
        } else {
            4.0
        };
        events.push(counter(ts, busy));
    }
    let bytes = profile(events);
    let mut s = Summarizer::new(&fixture_options());
    s.max_indexed = 3;
    parse(&bytes[..], &mut s).unwrap();
    let p = s.finish().parallelism.unwrap();
    let w = &p.low_windows[0];
    assert!(w.actions.iter().all(|a| a.alone_ms.is_none()), "{w:?}");
}

/// The `local` strategy waits for resources inside its execution row: the
/// process's time leaves the wait out. Only `Acquiring resources` rows are
/// waits for resources; the category's other locks are not.
#[test]
fn a_local_rows_wait_for_resources_is_no_process_time() {
    let s = summary_of(vec![
        x(
            "action resource lock",
            "Acquiring resources for: Executing genrule //:g",
            1_000,
            30_000,
            7,
        ),
        x("local action execution", "Genrule", 0, 50_000, 7),
        action("Executing genrule //:g", "Genrule", 0, 60_000, 7),
        x(
            "action resource lock",
            "action.enterActionExecution",
            100_000,
            9_000,
            8,
        ),
        x("general information", "subprocess.run", 110_000, 5_000, 8),
        action("Executing genrule //:h", "Genrule", 100_000, 20_000, 8),
    ]);
    let t = s.time.unwrap();
    assert_eq!((t.local_ms, t.resource_wait_ms), (20 + 5, 30));
}

/// An action Bazel writes late, once the index is full, may have started
/// early: a window it ran beside has no known time alone.
#[test]
fn an_action_left_out_of_the_index_may_have_started_early() {
    let mut events = vec![
        json!({"cat": "build phase marker", "name": LAUNCH, "ph": "X", "ts": -1_000, "dur": 1_000, "pid": 1, "tid": 1}),
        marker("Initialize command", 0),
        marker(EXECUTION_PHASE, 0),
        marker(COMPLETE_PHASE, 150_000_000),
        finishing(150_000_000),
        action("Genrule A", "Genrule", 0, 60_000_000, 9),
    ];
    for i in 0..4 {
        events.push(action(
            &format!("Genrule short {i}"),
            "Genrule",
            60_000_000,
            1_000_000,
            20 + i,
        ));
    }
    events.push(action("Genrule L", "Genrule", 0, 140_000_000, 30));
    for i in 0..750 {
        let ts = i * 200_000;
        let busy = if ts < 140_000_000 { 2.0 } else { 4.0 };
        events.push(counter(ts, busy));
    }
    let bytes = profile(events);
    let mut s = Summarizer::new(&fixture_options());
    s.max_indexed = 5;
    parse(&bytes[..], &mut s).unwrap();
    let p = s.finish().parallelism.unwrap();
    let a = p
        .low_windows
        .iter()
        .flat_map(|w| w.actions.iter())
        .find(|a| a.description == "Genrule A")
        .unwrap();
    assert_eq!(a.alone_ms, None, "{p:?}");
}

/// The execution phase the busy jobs are measured over: from `Build
/// artifacts`, or under Skymeld, where analysis and execution share one
/// phase, from the first action.
#[test]
fn the_execution_phase_starts_at_its_marker_or_under_skymeld_its_first_action() {
    for (phase, from) in [(EXECUTION_PHASE, 2_000_000), (SKYMELD_PHASE, 5_000_000)] {
        let mut events = vec![
            json!({"cat": "build phase marker", "name": LAUNCH, "ph": "X", "ts": -1_000, "dur": 1_000, "pid": 1, "tid": 1}),
            marker("Initialize command", 0),
            marker(phase, 2_000_000),
            marker(COMPLETE_PHASE, 20_000_000),
            finishing(20_000_000),
            action("Genrule a", "Genrule", 5_000_000, 1_000_000, 9),
        ];
        for i in 0..100 {
            events.push(counter(i * 200_000, 1.0));
        }
        let p = summary_of(events).parallelism.unwrap();
        assert_eq!(
            (p.execution_ms, p.host_cores),
            (ms(20_000_000 - from), None),
            "{phase}"
        );
    }
}
