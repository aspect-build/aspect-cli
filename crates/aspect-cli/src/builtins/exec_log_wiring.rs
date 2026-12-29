//! Every built-in task that spawns Bazel wires `BazelTrait.exec_log_event`,
//! and drains it before the `wait()` that would release its handle.
//!
//! `tests/exec_log_event.rs` proves the wiring works by running each task
//! against a fake Bazel and asserting on what the hook received, which is the
//! stronger test — but it can only cover the call sites it knows about. This one
//! reads the AXL sources and so covers the call sites that exist, which is what
//! turns "a new task forgot the wiring" from a silent omission into a failure.
//!
//! Coverage is per `ctx.bazel.build` / `.test` / `.run_all` / `.run` site, not
//! per file, because the tasks that drive Bazel more than once are exactly the
//! ones where a missing handle hides: a hook watching `aspect delivery` hears
//! about three invocations, and a per-file rule is satisfied by the first. A
//! spawn that deliberately carries no handle is named in `DEVIATIONS`, which
//! records that file's whole shape (spawn sites, handles, pumps) beside the
//! reason.
//! `sites` and `opens` are asserted for every row, so a stale entry fails rather
//! than lingering; `pumps` is only reached when the file opens a handle at all,
//! which leaves it recorded but unchecked on the two rows with `opens: 0`.
//!
//! A task that drains a `ctx.bazel.run_all` build itself ends it with
//! `finish_runs` (`bazel/invocation.axl`), which closes the handle and then
//! waits: each call of it counts as its caller's close, and the close in its
//! own body as no file's. Each call must be passed the handle its top-level
//! function opened last above it, with no wait on a build between that open
//! and the call; a nested `def` shares its outer function's scope.
//!
//! The same spawns fire `BazelTrait.profile_summary`: in a file that spawns
//! Bazel, each opened handle is matched by one `dispatch_profile_summary(`
//! call, and the file asks its spawns to summarize the profile
//! (`profile = bool(...)`) at least as often
//! (`every_hooked_spawn_dispatches_its_profile_summary`).
//!
//! The source tree is embedded at compile time, the same way the CLI embeds it
//! to ship it, so these assertions need no data dependency and no filesystem.

use include_dir::{Dir, DirEntry, include_dir};

static ASPECT: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

/// A real `ctx.bazel.build(` / `.test(` / `.run_all(` / `.run(` call, as this
/// tree formats them: the open paren ends the line. Prose mentions the calls
/// inline (`ctx.bazel.build(aspects = ...)`), so requiring the line to end
/// there is what separates a call site from a docstring. The run verbs are
/// spawn sites too: each is one `bazel build` with the same streams.
fn spawn_lines(source: &str) -> Vec<usize> {
    source
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let t = line.trim_end();
            t.ends_with("ctx.bazel.build(")
                || t.ends_with("ctx.bazel.test(")
                || t.ends_with("ctx.bazel.run_all(")
                || t.ends_with("ctx.bazel.run(")
        })
        .map(|(i, _)| i + 1)
        .collect()
}

/// Lines holding a `bazel_exec_log.<name>(` call: in a statement's code,
/// before any `#` comment and outside a docstring.
fn calls(source: &str, name: &str) -> Vec<usize> {
    let needle = format!("bazel_exec_log.{name}(");
    statement_lines(source)
        .into_iter()
        .filter(|(_, line)| code(line).contains(&needle))
        .map(|(n, _)| n)
        .collect()
}

/// The lines of `def finish_runs(`'s body in `source`, from the `def` to the
/// next line at the top level: the close there is made for each caller. An
/// empty range where `source` defines no `finish_runs`.
#[allow(clippy::reversed_empty_ranges)]
fn finish_runs_body(source: &str) -> std::ops::RangeInclusive<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let Some(start) = lines.iter().position(|l| l.starts_with("def finish_runs(")) else {
        return 1..=0;
    };
    let end = lines[start + 1..]
        .iter()
        .position(|l| !l.is_empty() && !l.starts_with(' '))
        .map_or(lines.len(), |n| start + 1 + n);
    start + 1..=end
}

/// `line` without its trailing `#` comment, trimmed. These checks read call
/// statements only, and none of them holds a `#` in a string.
fn code(line: &str) -> &str {
    line.split_once('#').map_or(line, |(code, _)| code).trim()
}

/// Each line of `source` outside a triple-quoted string, by number: where a
/// statement can be. A docstring's example of a call is prose.
fn statement_lines(source: &str) -> Vec<(usize, &str)> {
    let mut in_string = false;
    let mut out = Vec::new();
    for (i, line) in source.lines().enumerate() {
        let quotes = line.matches("\"\"\"").count();
        if !in_string && quotes == 0 {
            out.push((i + 1, line));
        }
        if quotes % 2 == 1 {
            in_string = !in_string;
        }
    }
    out
}

/// The arguments of a `finish_runs(` call, when `line` is one as this tree
/// writes them: the whole statement on one line before any `#` comment, bare,
/// assigned or returned. Prose names the call too, in a docstring sentence or
/// in a comment, so a line that only mentions it is not one.
fn finish_runs_call(line: &str) -> Option<Vec<&str>> {
    let t = code(line);
    let is_name = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
    };
    let call = t
        .strip_prefix("return ")
        .or_else(|| {
            t.split_once(" = ")
                .filter(|(lhs, _)| is_name(lhs))
                .map(|(_, rhs)| rhs)
        })
        .unwrap_or(t);
    let args = call.strip_prefix("finish_runs(")?.strip_suffix(')')?;
    Some(split_args(args))
}

/// `args` split at the commas outside any brackets, each trimmed.
fn split_args(args: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0);
    for (i, c) in args.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(args[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(args[start..].trim());
    out
}

/// The handle a `finish_runs` call is passed: its `xl` argument, by keyword
/// or third by position.
fn finish_runs_handle<'a>(args: &[&'a str]) -> Option<&'a str> {
    args.iter()
        .find_map(|a| {
            a.strip_prefix("xl")
                .and_then(|r| r.trim_start().strip_prefix('='))
        })
        .map(str::trim)
        .or_else(|| args.get(2).copied().filter(|a| !a.contains('=')))
}

/// Each `finish_runs` call in `source`, by line, with its arguments.
fn finish_runs_calls(source: &str) -> Vec<(usize, Vec<&str>)> {
    statement_lines(source)
        .into_iter()
        .filter_map(|(n, line)| finish_runs_call(line).map(|args| (n, args)))
        .collect()
}

/// The line of the top-level `def` that encloses line `n`, if any.
fn enclosing_def(source: &str, n: usize) -> Option<usize> {
    source
        .lines()
        .take(n)
        .enumerate()
        .filter(|(_, l)| l.starts_with("def "))
        .map(|(i, _)| i + 1)
        .last()
}

/// Each `bazel_exec_log.open(` call in `source`, by line, with the name it is
/// assigned to, or `None` when it is not assigned to one.
fn opened_handles(source: &str) -> Vec<(usize, Option<&str>)> {
    let lines: Vec<&str> = source.lines().collect();
    calls(source, "open")
        .into_iter()
        .map(|n| {
            let name = lines[n - 1]
                .trim()
                .split_once(" = ")
                .filter(|(_, rhs)| rhs.starts_with("bazel_exec_log.open("))
                .map(|(lhs, _)| lhs);
            (n, name)
        })
        .collect()
}

/// Lines that close an `exec_log_event` handle opened in `source`: a
/// `bazel_exec_log.close(` call outside [`finish_runs_body`], and each
/// [`finish_runs_call`], which closes its caller's handle before the build's
/// `runs.wait()`.
fn closes(source: &str) -> Vec<usize> {
    let body = finish_runs_body(source);
    let mut out: Vec<usize> = calls(source, "close")
        .into_iter()
        .filter(|line| !body.contains(line))
        .collect();
    out.extend(finish_runs_calls(source).into_iter().map(|(n, _)| n));
    out.sort();
    out
}

/// Lines where the invocation handle is awaited. The receiver is named `build`,
/// `handle` or `runs` at every site; a sink's `wait()` or the cancel probe's is
/// not what `close` has to precede. Prose names these calls too, so only a
/// statement's code counts, before any `#` comment and on a line outside a
/// docstring: the docstring of the drain itself explains the ordering. The
/// wait may sit anywhere in the statement, as in `runs.wait().code`, but not
/// inside a string literal, such as a flag's description.
fn handle_waits(source: &str) -> Vec<usize> {
    statement_lines(source)
        .into_iter()
        .filter(|(_, line)| {
            let t = code(line);
            ["build", "handle", "runs"].iter().any(|receiver| {
                t.match_indices(&format!("{receiver}.wait("))
                    .any(|(at, _)| {
                        let before = &t[..at];
                        !before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
                            && before.matches('"').count() % 2 == 0
                    })
            })
        })
        .map(|(n, _)| n)
        .collect()
}

/// One file whose wiring is not the default shape, recorded in full.
///
/// `sites` and `opens` are asserted for every row, so a file listed here cannot
/// quietly grow another spawn site or lose a handle: `sites` catches a new
/// invocation, `opens` one that stopped dispatching. Both are needed — recording
/// only `opens` would exempt the file's *spawn* count, so a new unwired
/// `ctx.bazel.build(` in a file already listed here would change nothing the
/// check looks at, and the files listed here are the ones most likely to grow
/// one.
///
/// `pumps` is the exception: `every_opened_handle_is_closed_and_pumped_as_recorded`
/// skips a file that opens no handle, so the `pumps: 0` recorded for
/// `cache_selection.axl` and `invocation_test.axl` documents those rows without
/// guarding them. A row with `opens` above zero has its `pumps` asserted.
struct Wiring {
    path: &'static str,
    /// Real `ctx.bazel.build(` / `.test(` / `.run_all(` / `.run(` call sites in
    /// the file.
    sites: usize,
    /// `bazel_exec_log.open` calls. Fewer than `sites` means some invocation
    /// dispatches nothing, which `why` has to justify.
    opens: usize,
    /// `bazel_exec_log.pump` calls. Fewer than `opens` means a handle is drained only
    /// at the end of its build — correct for a spawn with no event loop to pump
    /// from, and a timeliness difference rather than a lost entry.
    pumps: usize,
    why: &'static str,
}

/// The default: one handle per spawn site, pumped and closed once each. A file
/// absent from [`DEVIATIONS`] is held to it.
///
/// Add a row only for an invocation that cannot or should not carry a handle —
/// never for one whose wiring has not been written yet. The reason is the
/// record, so write one that will still answer the question in a year.
const DEVIATIONS: &[Wiring] = &[
    Wiring {
        path: "bazel/invocation.axl",
        sites: 2,
        opens: 1,
        pumps: 1,
        why: "`ctx.bazel.test` and `ctx.bazel.build` are the two arms of one \
              branch — the handle is opened above it, per attempt, and whichever \
              arm runs gets it",
    },
    Wiring {
        path: "cache_diff.axl",
        sites: 3,
        opens: 1,
        pumps: 0,
        why: "two of the three spawns are the probe's invalidate and observe \
              passes, which run under `--experimental_remote_require_cached`: it \
              denies anything not already cached, so nothing executes and there \
              is nothing to log. The third, `--mode=precise`'s pre-pass, does \
              execute and upload actions and is wired. It pumps nothing because \
              it asks for no event stream and so has no drain loop to pump from, \
              which leaves every hook firing from `close`",
    },
    Wiring {
        path: "delivery.axl",
        sites: 3,
        opens: 2,
        pumps: 2,
        why: "phase 2, the checksum re-run, has no handle on purpose: it is a \
              cache lookup over phase 1's warm analysis under \
              `--experimental_remote_require_cached`, so every spawn it would log \
              is either a probe for an action phase 1 already logged or a \
              `DeliveryHash` probe that stands for no work the user asked for. A \
              hook auditing spawns would double-count the first and have to learn \
              to ignore the second. The trait's `build_event` hooks are withheld \
              from that phase for the same reason, and the two streams describe \
              the same thing",
    },
    Wiring {
        path: "private/lib/cache_selection.axl",
        sites: 1,
        opens: 0,
        pumps: 0,
        why: "a `--noanalyze` probe: it prevents analysis and every build and \
              test action, so Bazel executes nothing. It also passes no \
              `execution_log`, so Bazel is never asked for a log and writes \
              none — there is nothing to dispatch",
    },
    Wiring {
        path: "bazel/invocation_test.axl",
        sites: 2,
        opens: 0,
        pumps: 0,
        why: "test fixtures driving ctx.bazel.build directly, not a task",
    },
];

fn deviation(path: &str) -> Option<&'static Wiring> {
    DEVIATIONS.iter().find(|w| w.path == path)
}

/// Every `.axl` in the built-in tree, as `(path, source)`.
fn sources() -> Vec<(String, &'static str)> {
    let mut out: Vec<(String, &'static str)> = ASPECT
        .find("**/*.axl")
        .expect("the glob is a literal")
        .filter_map(|entry| match entry {
            DirEntry::File(f) => Some((
                f.path().to_string_lossy().into_owned(),
                f.contents_utf8().expect("AXL sources are UTF-8"),
            )),
            DirEntry::Dir(_) => None,
        })
        .collect();
    out.sort();
    assert!(
        out.len() > 50,
        "the built-in tree should have been embedded; found {} files",
        out.len(),
    );
    out
}

/// Every spawn site opens a handle, unless the file says otherwise in full.
///
/// Per *site*, not per file: a file that drives Bazel several times would
/// otherwise pass on one wired call site while its other phases dispatched
/// nothing — `delivery.axl` has three. Counting sites makes the second and third
/// invocation of a multi-phase task decisions somebody made rather than call
/// sites nobody looked at.
#[test]
fn every_spawn_site_opens_a_handle_or_is_recorded() {
    for (path, source) in sources() {
        let sites = spawn_lines(source).len();
        if sites == 0 {
            continue;
        }
        let opens = calls(source, "open").len();
        let Some(w) = deviation(&path) else {
            assert_eq!(
                opens,
                sites,
                "{path} spawns Bazel at {sites} site(s) but opens {opens} \
                 `exec_log_event` handle(s), so some invocation dispatches nothing. \
                 Wire it as `builtins/aspect/bazel/exec_log.axl` documents (open \
                 before the spawn, pump in the drain loop, close before wait()), or \
                 add a DEVIATIONS row in {} recording this file's shape and why that \
                 spawn cannot carry a handle.",
                file!(),
            );
            continue;
        };
        assert_eq!(
            sites, w.sites,
            "{path} now has {sites} Bazel spawn site(s); DEVIATIONS records {}. A new \
             invocation needs its own handle, or the row needs updating together with \
             its reason ({}).",
            w.sites, w.why,
        );
        assert_eq!(
            opens, w.opens,
            "{path} opens {opens} `exec_log_event` handle(s); DEVIATIONS records {} \
             ({}). Update the row and its reason together, or wire the remaining \
             site(s).",
            w.opens, w.why,
        );
        assert!(
            w.opens < w.sites || w.pumps < w.opens,
            "{path} is in DEVIATIONS but now matches the default shape — drop the row",
        );
    }
}

/// Every spawn that opens an execution log handle also dispatches its
/// profile summary to the `profile_summary` hooks, and asks for one.
#[test]
fn every_hooked_spawn_dispatches_its_profile_summary() {
    let count = |source: &str, needle: &str| {
        statement_lines(source)
            .into_iter()
            .filter(|(_, line)| code(line).contains(needle))
            .count()
    };
    let mut checked = 0;
    for (path, source) in sources() {
        let opens = calls(source, "open").len();
        if opens == 0 || spawn_lines(source).is_empty() {
            continue;
        }
        checked += 1;
        let dispatches = count(source, "dispatch_profile_summary(");
        assert_eq!(
            dispatches, opens,
            "{path}: {opens} execution log handles opened, {dispatches} profile summaries dispatched"
        );
        let asked = count(source, "profile = bool(");
        assert!(
            asked >= dispatches,
            "{path}: {dispatches} profile summaries dispatched, but {asked} spawns ask for one"
        );
    }
    assert!(checked >= 8, "only {checked} files spawn hooked builds");
}

/// Every table row still describes a file that exists.
///
/// A row for a renamed or deleted file is an exemption nothing enforces and a
/// reason nobody can check, and it would silently excuse a *new* file that
/// happened to take the old path.
#[test]
fn every_recorded_deviation_matches_a_real_file() {
    let paths: Vec<String> = sources().into_iter().map(|(path, _)| path).collect();
    for w in DEVIATIONS {
        assert!(
            paths.iter().any(|p| p == w.path),
            "DEVIATIONS names {}, which is not in the built-in tree — the file was \
             renamed or removed, so drop or re-point the row",
            w.path,
        );
    }
}

/// Each opened handle is drained, and pumped as often as the file says.
///
/// `close` is not optional: without it a hook loses whatever had not arrived by
/// the end of the build. `pump` is, because a spawn with no event stream has no
/// drain loop to put one in — every hook then fires from `close`, which costs
/// timeliness and no entries. Both leave the task working, which is why they are
/// counted here rather than noticed.
#[test]
fn every_opened_handle_is_closed_and_pumped_as_recorded() {
    for (path, source) in sources() {
        let opens = calls(source, "open").len();
        if opens == 0 {
            continue;
        }
        if path.ends_with("_test.axl") || path == "bazel/exec_log.axl" {
            continue; // defines or unit-tests the verbs rather than using them
        }
        assert_eq!(
            closes(source).len(),
            opens,
            "{path}: one `exec_log.close` per `exec_log.open` — a handle that is \
             never drained loses every entry still in flight when `wait()` releases it \
             (a `finish_runs(ctx, runs, xl)` statement on one line, bare, assigned or \
             returned, counts as the close)",
        );
        let recorded = deviation(&path);
        let expected_pumps = recorded.map_or(opens, |w| w.pumps);
        assert_eq!(
            calls(source, "pump").len(),
            expected_pumps,
            "{path}: expected {expected_pumps} `exec_log.pump` call(s){}. Pump in the \
             invocation's own drain loop, or record the difference in DEVIATIONS in {}.",
            recorded.map_or(String::new(), |w| format!(" ({})", w.why)),
            file!(),
        );
    }
}

/// How far after an `exec_log.close` its `wait()` may sit. Every site has it on
/// the next line; the slack is for a comment, not for another statement that
/// could consume the stream.
const WAIT_WINDOW: usize = 5;

/// `close` precedes the `wait()` it guards, at every site.
///
/// A bound hook handle is a subscriber the log reader blocks for, and `wait()`
/// joins that reader — so the drain has to happen first. `wait()` releases a
/// still-bound handle rather than deadlocking, which is exactly what makes the
/// wrong order survive review: the build still passes, the hook just stops
/// receiving entries partway through.
#[test]
fn every_drain_precedes_the_wait_it_guards() {
    for (path, source) in sources() {
        let closes = calls(source, "close");
        if closes.is_empty() || path.ends_with("_test.axl") {
            continue;
        }
        let waits = handle_waits(source);
        for close in closes {
            assert!(
                waits
                    .iter()
                    .any(|w| *w > close && *w <= close + WAIT_WINDOW),
                "{path}:{close}: `exec_log.close` must be immediately followed by the \
                 invocation's `wait()`. Found the handle awaited at {waits:?}.",
            );
            assert!(
                !waits
                    .iter()
                    .any(|w| *w < close && *w + WAIT_WINDOW >= close),
                "{path}:{close}: `exec_log.close` runs after the `wait()` that \
                 releases its handle, so the hook loses every entry that had not \
                 arrived yet. Move the drain above the wait.",
            );
        }
    }
}

/// Only a statement that calls `finish_runs` counts as one: a docstring
/// sentence or example, or a comment naming it, does not.
#[test]
fn only_a_statement_calling_finish_runs_counts_as_a_call() {
    let args = |a: &[&'static str]| Some(a.to_vec());
    for (line, want) in [
        (
            "    finish_runs(ctx, runs, xl)",
            args(&["ctx", "runs", "xl"]),
        ),
        (
            "    status = finish_runs(ctx, runs, xl)",
            args(&["ctx", "runs", "xl"]),
        ),
        (
            "    self.status = finish_runs(ctx, runs, xl)",
            args(&["ctx", "runs", "xl"]),
        ),
        (
            "    return finish_runs(ctx, runs, xl = xl)",
            args(&["ctx", "runs", "xl = xl"]),
        ),
        (
            "    s = finish_runs(ctx, runs, xl)  # closes xl, then waits",
            args(&["ctx", "runs", "xl"]),
        ),
        (
            "    finish_runs(ctx, pick(a, b), xl)",
            args(&["ctx", "pick(a, b)", "xl"]),
        ),
        (
            "    end it with finish_runs(ctx, runs, xl), which closes it.",
            None,
        ),
        (
            "    runs.wait()  # finish_runs(ctx, runs, xl) waits too",
            None,
        ),
        ("    # finish_runs(ctx, runs, xl)", None),
        ("def finish_runs(ctx, runs, xl):", None),
        ("    finish_runs(", None),
    ] {
        assert_eq!(finish_runs_call(line), want, "{line:?}");
    }
    let docstring = "def f():\n    \"\"\"Ends it:\n\n    finish_runs(ctx, runs, xl)\n    \"\"\"\n    finish_runs(ctx, runs, xl)\n";
    assert_eq!(
        finish_runs_calls(docstring)
            .iter()
            .map(|(n, _)| *n)
            .collect::<Vec<_>>(),
        [6],
        "a docstring's example is prose",
    );
}

/// A `finish_runs` call's handle is its `xl` argument, by keyword in any
/// position or third by position.
#[test]
fn finish_runs_handle_reads_xl_by_keyword_or_third_position() {
    assert_eq!(finish_runs_handle(&["ctx", "runs", "xl"]), Some("xl"));
    assert_eq!(
        finish_runs_handle(&["ctx", "runs", "xl = handle"]),
        Some("handle")
    );
    assert_eq!(
        finish_runs_handle(&["ctx", "runs", "xl=handle"]),
        Some("handle")
    );
    assert_eq!(
        finish_runs_handle(&["xl = handle", "runs = runs", "ctx = ctx"]),
        Some("handle")
    );
    assert_eq!(finish_runs_handle(&["ctx", "runs"]), None);
}

/// Only a statement that waits on a `build`, `handle` or `runs` counts as a
/// wait, before any comment and outside a docstring or string literal.
#[test]
fn only_a_statement_waiting_on_the_build_counts_as_a_wait() {
    let source = "def f():\n    \"\"\"Then:\n\n    runs.wait()\n    \"\"\"\n    \
                  runs.wait()  # early\n    status = build.wait()\n    phase_runs.wait()\n    \
                  # runs.wait()\n    sink.wait()\n    code = runs.wait().code\n    \
                  description = \"Ends before `build.wait()` returns.\",\n";
    assert_eq!(handle_waits(source), [6, 7, 11]);
}

/// Only a statement's code counts as a `bazel_exec_log` call, not a comment
/// or a docstring naming one.
#[test]
fn only_a_statement_calling_bazel_exec_log_counts_as_a_call() {
    let source = "def f():\n    \"\"\"Then:\n\n    bazel_exec_log.close(ctx, xl)\n    \"\"\"\n    \
                  pass  # instead of bazel_exec_log.close(ctx, xl)\n    \
                  # bazel_exec_log.close(ctx, xl)\n    \
                  bazel_exec_log.close(ctx, xl)  # must precede wait()\n";
    assert_eq!(calls(source, "close"), [8]);
}

/// Each `finish_runs` call closes the handle its top-level function opened
/// last above it, and nothing waits on a build between that open and the
/// call.
///
/// [`closes`] counts the call as that handle's close, which holds only if the
/// call is passed it: a handle opened and never handed over is drained by
/// nobody. A `runs.wait()` of the caller's own before the call releases the
/// handle first, and the hook loses every entry that had not arrived yet.
#[test]
fn every_finish_runs_call_closes_the_handle_opened_above_it_before_any_wait() {
    for (path, source) in sources() {
        let calls = finish_runs_calls(source);
        if calls.is_empty() || path.ends_with("_test.axl") {
            continue;
        }
        let opens = opened_handles(source);
        let waits = handle_waits(source);
        for (line, args) in calls {
            let def = enclosing_def(source, line).unwrap_or(0);
            let Some(&(opened, name)) = opens.iter().rev().find(|(n, _)| *n < line && *n > def)
            else {
                panic!(
                    "{path}:{line}: `finish_runs` has no `bazel_exec_log.open` above it in its \
                     function. Open the handle there, or have the function that opened it \
                     call `finish_runs`."
                );
            };
            let Some(name) = name else {
                panic!(
                    "{path}:{opened}: assign this `bazel_exec_log.open` handle to a name, \
                     so the `finish_runs` call at {line} can be checked to close it"
                );
            };
            assert_eq!(
                finish_runs_handle(&args),
                Some(name),
                "{path}:{line}: `finish_runs` must be passed `{name}`, the handle opened at \
                 {opened}, so that handle is closed before its build's wait",
            );
            let early: Vec<&usize> = waits
                .iter()
                .filter(|w| **w > opened && **w < line)
                .collect();
            assert!(
                early.is_empty(),
                "{path}:{line}: the build is awaited at {early:?}, before `finish_runs` \
                 closes `{name}`, so the hook loses every entry that had not arrived yet. \
                 Let `finish_runs` do the wait.",
            );
        }
    }
}

/// `finish_runs` closes the handle it is given, then waits, since
/// [`closes`] counts each call of it as its caller's close.
/// [`every_drain_precedes_the_wait_it_guards`] holds that close to the order.
#[test]
fn finish_runs_closes_the_handle_before_it_waits() {
    const PATH: &str = "bazel/invocation.axl";
    let (_, source) = sources()
        .into_iter()
        .find(|(p, _)| p == PATH)
        .unwrap_or_else(|| panic!("{PATH} should be embedded in the built-in tree"));
    let body = finish_runs_body(source);
    assert!(!body.is_empty(), "{PATH} should define `finish_runs`");
    let closed: Vec<usize> = calls(source, "close")
        .into_iter()
        .filter(|line| body.contains(line))
        .collect();
    assert_eq!(
        closed.len(),
        1,
        "{PATH}: `finish_runs` must close the handle it is given once: every task \
         that ends a `ctx.bazel.run_all` build with it relies on that close",
    );
    assert!(
        handle_waits(source)
            .iter()
            .any(|w| body.contains(w) && *w > closed[0]),
        "{PATH}: `finish_runs` must wait on the build after its close",
    );
}

/// `delivery.axl`'s phase 3 resolves its `execution_log` from `phase_1_2_runs`,
/// and only the arm where phases 1/2 were skipped may pass the trait's file sinks.
///
/// `tests/exec_log_event.rs` covers that arm behaviourally: with phases 1/2
/// skipped, phase 3 is the task's only build, so it writes the sinks and the
/// uploader's `build_end` is handed a file. The *other* arm — the common path,
/// where phase 1 already wrote the sinks and `build_end` already claimed and
/// deleted them — has no behavioural guard, because reaching it needs a remote
/// cache answering `GetActionResult` and the basil fake serves none. Reverting it
/// to an unconditional `xl.sinks or False` therefore leaves every test in that
/// file passing while restoring the leak it fixed: phase 3's log is written to a
/// path no `build_end` will claim. "One task, several invocations" in
/// `builtins/aspect/bazel/exec_log.axl` says what that costs.
///
/// So this asserts on the resolved value in the source rather than on observed
/// behaviour. It is whitespace-insensitive but otherwise literal, which is the
/// point: the branch, not just its effect, is what must not be flattened.
#[test]
fn delivery_phase_3_withholds_the_file_sinks_when_phases_1_and_2_ran() {
    const PATH: &str = "delivery.axl";
    const EXPECTED: &str = "if phase_1_2_runs: \
                            phase3_execution_log = [xl.entries] if xl.entries != None else False \
                            else: phase3_execution_log = xl.sinks or False";

    let (_, source) = sources()
        .into_iter()
        .find(|(p, _)| p == PATH)
        .unwrap_or_else(|| panic!("{PATH} should be embedded in the built-in tree"));
    let flat = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let wanted = EXPECTED.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(
        flat.contains(&wanted),
        "{PATH}: phase 3 must choose its `execution_log` from `phase_1_2_runs`, \
         passing `[xl.entries]` when phases 1/2 ran and `xl.sinks` only when they \
         were skipped. Expected to find:\n\n{wanted}\n\nIf this block was \
         reformatted, update the expectation. If the branch was removed, restore \
         it: writing the trait's file sinks from an invocation whose `build_end` \
         has already run leaves the execution log on disk with nothing to delete \
         it. See \"One task, several invocations\" in \
         `builtins/aspect/bazel/exec_log.axl`.",
    );
}
