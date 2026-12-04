//! The parallel-callback spike: frozen extension callbacks called from many
//! threads at once, each call with its own `Module` and `Evaluator`, must give
//! exactly what a serial run gives. Also covers what callbacks can use (AXL
//! value types and the standard library) and what they cannot (changing frozen
//! module state), and how errors and prints come back.
//!
//! `throughput` is ignored by default; it prints calls per second by thread
//! count for `docs/orion/spikes/parallel-axl.md`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use super::Fixture;
use crate::generate::{
    AttrValue, CallbackError, GenerateOutput, GenerateRequest, generate, with_worker,
};
use crate::language::LanguageSpec;

/// A language whose `generate` does the kind of work real ones do: classify
/// sources with records and enums from its module, consult frozen module-level
/// tables, build strings, dicts and sorted lists, call a loaded helper, and
/// emit rules with placeholders. A directory named `boom` fails; every call
/// prints one line.
const WORKLOAD: &str = r#"
load("@orion//orion.axl", "orion")
load("./util.axl", "stem")

_STD = {"fmt": True, "os": True, "strings": True, "io": True}
_Info = record(name = str, test = bool, words = list[str])
_Mode = enum("lib", "bin")

def _classify(path: str) -> _Info:
    s = stem(path)
    return _Info(name = s, test = s.endswith("_test"), words = s.split("_"))

def _generate(ctx: orion.GenerateContext) -> None:
    if ctx.rel.endswith("boom"):
        fail("cannot generate {}".format(ctx.rel))
    infos = [_classify(s.path) for s in ctx.sources.src]
    libs = sorted([i for i in infos if not i.test], key = lambda i: i.name)
    tests = sorted([i.name for i in infos if i.test])
    deps = {}
    for info in libs:
        for word in info.words:
            if word in _STD:
                continue
            deps[f"{ctx.rel}/{word}".lower()] = True
    mode = _Mode("bin") if any([i.name == "main" for i in libs]) else _Mode("lib")
    meta = struct(count = len(libs), mode = mode.value)
    print("{} {}".format(ctx.rel, meta.count))
    name = ctx.rel.replace("/", "_") or "root"
    if libs:
        ctx.targets.add(
            "x_library",
            name,
            attrs = {
                "srcs": [i.name + ".src" for i in libs],
                "deps": [orion.Import("x", d) for d in sorted(deps.keys())],
                "count": meta.count,
                "mode": meta.mode,
                "summary": json.encode({"n": len(libs), "words": len(deps)}),
                "env": {"REL": ctx.rel.upper()},
            },
            provides = [orion.Symbol("x", ctx.rel)],
        )
    if tests:
        ctx.targets.add("x_test", name + "_test", attrs = {"srcs": tests, "flaky": False, "size": None})

x = orion.language(
    name = "x",
    api = 0,
    kinds = [orion.kind(name = "x_library"), orion.kind(name = "x_test")],
    sources = {"src": orion.match.extensions(".src")},
    generate = _generate,
)

def _noop(ctx: orion.GenerateContext) -> None:
    pass

noop = orion.language(name = "noop", api = 0, sources = {"src": orion.match.extensions(".src")}, generate = _noop)
"#;

const UTIL: &str = r#"
def stem(path: str) -> str:
    return path.split("/")[-1].removesuffix(".src")
"#;

fn workload() -> crate::loader::Extensions {
    Fixture::new(&[("x.axl", WORKLOAD), ("util.axl", UTIL)])
        .load("x.axl", &["x", "noop"])
        .unwrap()
}

/// `n` requests with deterministic, varied sources; every 97th is a `boom`
/// directory, which fails.
fn requests(n: usize) -> Vec<GenerateRequest> {
    const WORDS: &[&str] = &["fmt", "os", "parse", "lex", "io", "util", "main", "net"];
    (0..n)
        .map(|i| {
            let rel = if i % 97 == 13 {
                format!("pkg{i}/boom")
            } else {
                format!("pkg{}/sub{}", i % 31, i)
            };
            let files = (0..(3 + i % 23))
                .map(|j| {
                    let a = WORDS[(i * 7 + j) % WORDS.len()];
                    let b = WORDS[(i + j * 3) % WORDS.len()];
                    let test = if (i + j) % 5 == 0 { "_test" } else { "" };
                    format!("{a}_{b}{j}{test}.src")
                })
                .collect();
            GenerateRequest {
                rel,
                sources: vec![("src".into(), files)],
                ..Default::default()
            }
        })
        .collect()
}

type Outcome = Result<GenerateOutput, CallbackError>;

/// How many calls each worker makes before it ends and frees its heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Calls {
    /// A fresh worker for every call.
    PerCall,
    /// A worker for every batch of this many calls.
    PerBatch(usize),
}

/// Run every request on `threads` threads pulling from one queue, a worker
/// per batch of 32 calls, and return the outcomes in request order.
fn run(spec: &LanguageSpec, requests: &[GenerateRequest], threads: usize) -> Vec<Outcome> {
    run_with(spec, requests, threads, Calls::PerBatch(32))
}

fn run_with(
    spec: &LanguageSpec,
    requests: &[GenerateRequest],
    threads: usize,
    calls: Calls,
) -> Vec<Outcome> {
    let next = AtomicUsize::new(0);
    let take = || {
        let i = next.fetch_add(1, Ordering::Relaxed);
        requests.get(i).map(|r| (i, r))
    };
    let mut done: Vec<(usize, Outcome)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| match calls {
                    Calls::PerCall => std::iter::from_fn(take)
                        .map(|(i, request)| (i, generate(spec, request)))
                        .collect(),
                    Calls::PerBatch(n) => {
                        let mut out = Vec::new();
                        loop {
                            let batch = with_worker(|worker| {
                                std::iter::from_fn(take)
                                    .take(n)
                                    .map(|(i, request)| (i, worker.generate(spec, request)))
                                    .collect::<Vec<_>>()
                            });
                            if batch.is_empty() {
                                return out;
                            }
                            out.extend(batch);
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, outcome)| outcome).collect()
}

#[test]
fn language_specs_are_shared_between_threads() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<LanguageSpec>();
    send_sync::<starlark::environment::FrozenModule>();
}

#[test]
fn parallel_generate_matches_a_serial_run() {
    let spec = workload().languages[0].spec.clone();
    let requests = requests(400);
    let serial = run(&spec, &requests, 1);
    assert_eq!(
        serial.iter().filter(|o| o.is_err()).count(),
        4,
        "the boom directories fail"
    );
    assert!(serial.iter().flatten().all(|o| o.messages.len() == 1));
    for round in 0..3 {
        for threads in [2, 3, 4, 8, 16] {
            let parallel = run(&spec, &requests, threads);
            assert!(
                parallel == serial,
                "round {round}, {threads} threads: outcomes differ from the serial run"
            );
        }
    }
}

#[test]
fn a_worker_matches_fresh_calls_and_survives_failures() {
    let spec = workload().languages[0].spec.clone();
    let requests = requests(400);
    let fresh = run_with(&spec, &requests, 1, Calls::PerCall);
    assert!(fresh == run_with(&spec, &requests, 1, Calls::PerBatch(usize::MAX)));
}

/// Starlark collects garbage only between module-level statements, never
/// during a function call, so a worker's heap keeps what every call allocated
/// until the worker ends. This pins that down: if it changes, workers can
/// live longer.
#[test]
fn a_worker_heap_grows_with_every_call() {
    let spec = workload().languages[0].spec.clone();
    let requests = requests(200);
    let (after_one, after_all) = with_worker(|worker| {
        let _ = worker.generate(&spec, &requests[0]);
        let after_one = worker.allocated_bytes();
        for request in &requests[1..] {
            let _ = worker.generate(&spec, request);
        }
        (after_one, worker.allocated_bytes())
    });
    assert!(
        after_all > after_one * 50,
        "{after_one} bytes after one call, {after_all} after {}",
        requests.len()
    );
}

#[test]
fn callbacks_use_axl_value_types_and_the_standard_library() {
    let spec = workload().languages[0].spec.clone();
    let out = generate(
        &spec,
        &GenerateRequest {
            rel: "a/b".into(),
            sources: vec![(
                "src".into(),
                vec![
                    "parse_fmt.src".into(),
                    "main.src".into(),
                    "lex_test.src".into(),
                ],
            )],
            ..Default::default()
        },
    )
    .unwrap();
    let s = |v: &str| AttrValue::String(v.into());
    assert_eq!(out.messages, vec![crate::Message::Print("a/b 2".into())]);
    assert_eq!(out.targets.len(), 2);
    let lib = &out.targets[0];
    assert_eq!((lib.kind.as_str(), lib.name.as_str()), ("x_library", "a_b"));
    assert_eq!(
        lib.attrs[0],
        (
            "srcs".into(),
            AttrValue::List(vec![s("main.src"), s("parse_fmt.src")])
        )
    );
    let deps = match &lib.attrs[1].1 {
        AttrValue::List(items) => items
            .iter()
            .map(|d| match d {
                AttrValue::Import(i) => i.imp.clone(),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert_eq!(deps, vec!["a/b/main", "a/b/parse"]);
    assert_eq!(lib.attrs[2], ("count".into(), AttrValue::Int(2)));
    assert_eq!(lib.attrs[3], ("mode".into(), s("bin")));
    assert_eq!(lib.attrs[4], ("summary".into(), s(r#"{"n":2,"words":2}"#)));
    assert_eq!(
        lib.attrs[5],
        (
            "env".into(),
            AttrValue::Dict(vec![("REL".into(), s("A/B"))])
        )
    );
    let test = &out.targets[1];
    assert_eq!(
        test.attrs,
        vec![
            ("srcs".into(), AttrValue::List(vec![s("lex_test")])),
            ("flaky".into(), AttrValue::Bool(false)),
            ("size".into(), AttrValue::None),
        ]
    );
}

#[test]
fn fail_becomes_a_callback_error_with_a_traceback() {
    let spec = workload().languages[0].spec.clone();
    let err = generate(
        &spec,
        &GenerateRequest {
            rel: "boom".into(),
            sources: vec![],
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err.language, "x");
    assert!(err.message.contains("cannot generate boom"), "{err}");
    assert!(err.message.contains("x.axl"), "{err}");
}

/// Emits whatever `ctx.rel` names, to exercise what the core refuses.
const MISUSE: &str = r#"
load("@orion//orion.axl", "orion")

_SEEN = []
_TABLE = {"a": 1}

def _generate(ctx):
    if ctx.rel == "append":
        _SEEN.append(ctx.rel)
    elif ctx.rel == "set":
        _TABLE["b"] = 2
    elif ctx.rel == "kind":
        ctx.targets.add("other_kind", "a")
    elif ctx.rel == "twice":
        ctx.targets.add("k", "a")
        ctx.targets.add("k", "a")
    elif ctx.rel == "struct":
        ctx.targets.add("k", "a", attrs = {"x": struct(a = 1)})
    elif ctx.rel == "key":
        ctx.targets.add("k", "a", attrs = {"x": {1: "a"}})
    elif ctx.rel == "return":
        return 1
    elif ctx.rel == "group":
        return ctx.sources.missing

lang = orion.language(name = "lang", api = 0, kinds = [orion.kind(name = "k")], generate = _generate)
"#;

#[test]
fn frozen_module_state_and_invalid_emissions_are_refused() {
    let fx = Fixture::new(&[("m.axl", MISUSE)]);
    let spec = fx.load("m.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    for (rel, want) in [
        ("append", "mmutable"),
        ("set", "mmutable"),
        (
            "kind",
            "kind `other_kind` is declared by no language of the run",
        ),
        ("twice", "rule `a` is emitted twice"),
        ("struct", "a `struct` cannot be an attribute value"),
        ("key", "dict keys must be strings"),
        ("return", "generate returned `int`"),
        ("group", "missing"),
    ] {
        let err = generate(
            &spec,
            &GenerateRequest {
                rel: rel.into(),
                sources: vec![],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.message.contains(want), "{rel}: {err}");
        let codes: &[&str] = if rel == "twice" {
            &["duplicate-rule"]
        } else {
            &[]
        };
        assert_eq!(err.codes, codes, "{rel}");
    }
}

#[test]
fn a_kind_another_language_declares_may_be_emitted() {
    let fx = Fixture::new(&[("m.axl", MISUSE)]);
    let spec = fx.load("m.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let out = generate(
        &spec,
        &GenerateRequest {
            rel: "kind".into(),
            run_kinds: std::sync::Arc::new(vec!["other_kind".into()]),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(out.targets[0].kind, "other_kind");
}

/// How many of `requests` the language `label` generates without failing:
/// all of them for the no-op, all but the `boom` directories for the workload.
fn expect_ok(label: &str, requests: &[GenerateRequest]) -> usize {
    match label {
        "noop" => requests.len(),
        _ => requests.iter().filter(|r| !r.rel.ends_with("boom")).count(),
    }
}

/// Calls per second by thread count, for the no-op callback (the fixed cost
/// of a call) and for the workload, with a worker per call and per batch. Run
/// with `cargo test -p orion-axl --release throughput -- --ignored --nocapture`.
#[test]
#[ignore]
fn throughput() {
    let ext = workload();
    let requests = requests(20000);
    for (label, spec, calls) in [
        ("noop", &ext.languages[1].spec, Calls::PerCall),
        ("noop", &ext.languages[1].spec, Calls::PerBatch(256)),
        ("workload", &ext.languages[0].spec, Calls::PerCall),
        ("workload", &ext.languages[0].spec, Calls::PerBatch(256)),
    ] {
        let mut base = 0.0;
        for threads in [1, 2, 4, 8, 12, 16] {
            let start = Instant::now();
            let outcomes = run_with(spec, &requests, threads, calls);
            let secs = start.elapsed().as_secs_f64();
            assert_eq!(
                outcomes.iter().filter(|o| o.is_ok()).count(),
                expect_ok(label, &requests)
            );
            let rate = requests.len() as f64 / secs;
            if threads == 1 {
                base = rate;
            }
            println!(
                "{label:>8} {calls:?} threads={threads:>2} calls/s={rate:>10.0} speedup={:.2}",
                rate / base
            );
        }
    }
}
