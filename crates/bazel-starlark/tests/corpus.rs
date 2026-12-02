//! The formatter parity corpus in `orion/parity/buildfile/`: every case formats an
//! input and compares the bytes with what buildtools' `build.Format` produces, at
//! both buildtools commits the port reproduces ([`Buildtools`]).
//!
//! Suites:
//!
//! - `buildtools/testdata`: buildtools' own `build/testdata` pairs at 2eb4fccefb52,
//!   run the way that commit's `print_test.go` runs them (each golden is
//!   idempotent under the parsers its name allows, each `.in` formats to its
//!   goldens, BUILD goldens survive `.bzl` formatting and `.bzl` goldens format to
//!   BUILD goldens, `.error` files fail to parse), including the flags its tests
//!   set for `.stripslashes.` and `050.` cases.
//! - `buildtools/testdata-eaa4d125b423`: the same at eaa4d125b423, formatted as that
//!   commit, the way its `print_test.go` runs them: goldens are idempotent only
//!   under their own parser (`.build.golden` BUILD, `.bzl.golden` `.bzl`), a plain
//!   `.golden` is the output of all three parsers, `.default.golden` of the default
//!   one, and case 077 (sorted only as `.bzl`) skips the BUILD/`.bzl` cross checks.
//!   Its case ids end in `@eaa4d125b423`.
//! - `corpus` (real files), `mutants` (real files mutated to undo what the formatter
//!   does) and `regressions` (minimised reproductions of fixed port bugs): sets
//!   described by their `manifest.tsv` (see `orion/parity/buildfile/sets.py`). A
//!   case `<name>` formats `<name>.in`, parsed as `build.Parse` parses `<name>`, and
//!   compares it with its golden, or with the input itself when buildtools leaves it
//!   unchanged, or expects a syntax error. Every case runs at both commits: as
//!   `<set>/<name>` at 2eb4fccefb52 and as `<set>/<name>@eaa4d125b423` at
//!   eaa4d125b423, which expects its own row's result or, without one, the same
//!   result as 2eb4fccefb52.
//!
//! The committed `corpus` and `mutants` are subsets of full sets that
//! `orion/parity/buildfile/full.sh` regenerates from pinned sources; with
//! `ORION_BUILDFILE_SETS` pointing at them the test runs the full sets instead.
//! Mutants are also counted per mutation kind and file type.
//!
//! `passing.txt` is a ratchet: every case listed there must exist and pass,
//! everything else is reported without failing the test. Run with
//! `ORION_UPDATE_PASSING=1` (on the committed sets) to rewrite the list from the
//! cases that pass now. No Go runs here.
//!
//! With `ORION_BUILDFILE_RESULTS=<path>` the test also writes every case's
//! outcome to that file as JSON, before checking the ratchet, for the agent loop
//! in `orion/parity/loop/`:
//!
//! ```text
//! {"cases": [{"id": ..., "gating": bool, "status": "pass" | "fail",
//!             "category": ..., "detail": ..., "input": ..., "golden": ...,
//!             "kinds": [...]}]}
//! ```
//!
//! Every case gates, so `gating` is always true. `category` and `detail` are empty
//! for a passing case; `input` and `golden` are relative to the repository root
//! when they lie inside it, and `golden` is empty for a syntax-error case.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use bazel_starlark::{Buildtools, FileType, Rewriter, file_type_with, parse_as_with, print};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn root() -> PathBuf {
    repo_root().join("orion/parity/buildfile")
}

enum Check {
    /// Format `input` as `ty` and compare with `golden`.
    Format {
        input: PathBuf,
        golden: PathBuf,
        name: String,
        ty: FileType,
        strip_slashes: bool,
        shorten: bool,
    },
    /// `input` must not parse.
    SyntaxError {
        input: PathBuf,
        name: String,
        ty: FileType,
    },
}

struct Case {
    id: String,
    buildtools: Buildtools,
    /// The mutation kinds of a mutant, for the report.
    kinds: Vec<String>,
    check: Check,
}

/// The buildtools commit `bazel-starlark` formats as by default, as the manifests
/// name it.
const DEFAULT_COMMIT: &str = "2eb4fccefb52";

/// The other buildtools commit, as the manifests and case ids name it.
const EAA4_COMMIT: &str = "eaa4d125b423";

/// The generated sets, real files and mutants: under `ORION_BUILDFILE_SETS` when set
/// (the full sets that `orion/parity/buildfile/full.sh` generates), otherwise the
/// committed subsets.
const SETS: [&str; 2] = ["corpus", "mutants"];

/// Hand-written sets, always the committed ones.
const FIXED_SETS: [&str; 1] = ["regressions"];

/// The outcome of a failing case: a category for grouping and a detail.
struct Failure {
    category: String,
    detail: String,
}

fn ty_name(ty: FileType) -> &'static str {
    match ty {
        FileType::Build => "build",
        FileType::Bzl => "bzl",
        FileType::Default => "default",
        FileType::Workspace => "workspace",
        FileType::Module => "module",
        FileType::Repo => "repo",
        FileType::Vendor => "vendor",
    }
}

/// The suffix of the ids of cases at `buildtools`.
fn id_suffix(buildtools: Buildtools) -> String {
    match buildtools {
        Buildtools::At2eb4fcc => String::new(),
        Buildtools::AtEaa4d125 => format!("@{EAA4_COMMIT}"),
    }
}

/// The cases of buildtools' `build/testdata` in `dir`, as the `print_test.go` of
/// the commit `buildtools` runs them (see the module docs).
fn buildtools_cases(dir_name: &str, buildtools: Buildtools) -> Vec<Case> {
    let eaa4 = buildtools == Buildtools::AtEaa4d125;
    let dir = root().join("buildtools").join(dir_name);
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("buildtools testdata")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let exists = |n: &str| dir.join(n).exists();
    let suffix = id_suffix(buildtools);
    let mut cases = Vec::new();
    let mut format = |suite: &str, input: &str, golden: &str, ty: FileType| {
        let id = format!(
            "buildtools/{suite}/{input}->{golden}@{}{suffix}",
            ty_name(ty)
        );
        cases.push(Case {
            id,
            buildtools,
            kinds: Vec::new(),
            check: Check::Format {
                input: dir.join(input),
                golden: dir.join(golden),
                name: format!("testdata/{input}"),
                ty,
                strip_slashes: golden.contains(".stripslashes."),
                shorten: golden.starts_with("050."),
            },
        });
    };
    let bzl_types = [FileType::Bzl, FileType::Default];
    // Cases whose `.bzl` formatting sorts what BUILD formatting does not, so the
    // two goldens do not convert into each other.
    let irreversible = |prefix: &str| eaa4 && prefix == "077";

    for n in names.iter().filter(|n| n.ends_with(".golden")) {
        if eaa4 {
            if n.ends_with(".build.golden") {
                format("golden", n, n, FileType::Build);
            } else if n.ends_with(".bzl.golden") {
                format("golden", n, n, FileType::Bzl);
            }
            continue;
        }
        if !n.ends_with(".bzl.golden") {
            format("golden", n, n, FileType::Build);
        }
        if !n.ends_with(".build.golden") {
            for ty in bzl_types {
                format("golden", n, n, ty);
            }
        }
    }
    for n in names.iter().filter(|n| n.ends_with(".in")) {
        let prefix = &n[..n.len() - 3];
        if eaa4 {
            let outs = [
                (
                    "golden",
                    &[FileType::Default, FileType::Bzl, FileType::Build][..],
                ),
                ("default.golden", &[FileType::Default]),
                ("bzl.golden", &[FileType::Bzl]),
                ("build.golden", &[FileType::Build]),
                ("stripslashes.golden", &[FileType::Build]),
            ];
            for (ext, types) in outs {
                let out = format!("{prefix}.{ext}");
                if exists(&out) {
                    for ty in types {
                        format("rewrite", n, &out, *ty);
                    }
                }
            }
        } else {
            let (out_bzl, out_build) = if exists(&format!("{prefix}.golden")) {
                (format!("{prefix}.golden"), format!("{prefix}.golden"))
            } else {
                (
                    format!("{prefix}.bzl.golden"),
                    format!("{prefix}.build.golden"),
                )
            };
            for ty in bzl_types {
                format("rewrite", n, &out_bzl, ty);
            }
            format("rewrite", n, &out_build, FileType::Build);
            let strip = format!("{prefix}.stripslashes.golden");
            if exists(&strip) {
                format("rewrite", n, &strip, FileType::Build);
            }
        }
        let build = format!("{prefix}.build.golden");
        if exists(&build) && !irreversible(prefix) {
            for ty in bzl_types {
                format("build_as_bzl", &build, &build, ty);
            }
            format(
                "bzl_as_build",
                &format!("{prefix}.bzl.golden"),
                &build,
                FileType::Build,
            );
        }
    }
    for n in names.iter().filter(|n| n.ends_with(".error")) {
        for ty in bzl_types {
            cases.push(Case {
                id: format!("buildtools/error/{n}@{}{suffix}", ty_name(ty)),
                buildtools,
                kinds: Vec::new(),
                check: Check::SyntaxError {
                    input: dir.join(n),
                    name: "testdata/x".to_string(),
                    ty,
                },
            });
        }
    }
    cases
}

/// The buildtools commit that settled a manifest row, from its module version.
fn commit_of(version: &str) -> &str {
    version.rsplit('-').next().unwrap_or(version)
}

/// The cases of a set directory, two for each case of its `manifest.tsv` (see
/// `orion/parity/buildfile/sets.py`): `<set>/<case>` at 2eb4fccefb52, and
/// `<set>/<case>@eaa4d125b423` at eaa4d125b423 with that commit's row, or the
/// 2eb4fccefb52 row where it has none (the commits agree on the case).
fn set_cases(sets: &Path, set: &str) -> Vec<Case> {
    let dir = sets.join(set);
    let manifest = std::fs::read_to_string(dir.join("manifest.tsv"))
        .unwrap_or_else(|e| panic!("{}: {e}", dir.join("manifest.tsv").display()));
    let mut rows: Vec<(String, String, String, Vec<String>)> = Vec::new();
    for line in manifest.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let [name, expect, version, _seed, kinds] = fields[..] else {
            panic!("malformed manifest row {line:?}");
        };
        let kinds = if kinds == "-" {
            Vec::new()
        } else {
            kinds.split(',').map(str::to_string).collect()
        };
        let commit = commit_of(version);
        assert!(
            commit == DEFAULT_COMMIT || commit == EAA4_COMMIT,
            "unknown buildtools version in {line:?}"
        );
        rows.push((
            name.to_string(),
            expect.to_string(),
            commit.to_string(),
            kinds,
        ));
    }
    let mut cases = Vec::new();
    for (name, expect, commit, kinds) in &rows {
        if commit != DEFAULT_COMMIT {
            continue;
        }
        let own = rows
            .iter()
            .find(|r| &r.0 == name && r.2 == EAA4_COMMIT)
            .map(|r| (r.1.as_str(), EAA4_COMMIT));
        for (buildtools, (expect, commit)) in [
            (Buildtools::At2eb4fcc, (expect.as_str(), DEFAULT_COMMIT)),
            (
                Buildtools::AtEaa4d125,
                own.unwrap_or((expect.as_str(), DEFAULT_COMMIT)),
            ),
        ] {
            let input = dir.join(format!("{name}.in"));
            let ty = file_type_with(name, buildtools);
            let golden = match expect {
                "unchanged" => input.clone(),
                "golden" if commit == DEFAULT_COMMIT => dir.join(format!("{name}.golden")),
                "golden" => dir.join(format!("{name}.{commit}.golden")),
                "error" => {
                    cases.push(Case {
                        id: format!("{set}/{name}{}", id_suffix(buildtools)),
                        buildtools,
                        kinds: kinds.clone(),
                        check: Check::SyntaxError {
                            input,
                            name: name.clone(),
                            ty,
                        },
                    });
                    continue;
                }
                _ => panic!("unknown expectation {expect:?} of {set}/{name}"),
            };
            cases.push(Case {
                id: format!("{set}/{name}{}", id_suffix(buildtools)),
                buildtools,
                kinds: kinds.clone(),
                check: Check::Format {
                    input,
                    golden,
                    ty,
                    name: name.clone(),
                    strip_slashes: false,
                    shorten: false,
                },
            });
        }
    }
    cases
}

/// The first line where `got` and `want` differ, for the failure report.
fn first_difference(got: &str, want: &str) -> String {
    let g: Vec<&str> = got.split('\n').collect();
    let w: Vec<&str> = want.split('\n').collect();
    for i in 0..g.len().max(w.len()) {
        let (a, b) = (g.get(i).copied(), w.get(i).copied());
        if a != b {
            return format!(
                "line {}: got {:?}, want {:?}",
                i + 1,
                a.unwrap_or("<eof>"),
                b.unwrap_or("<eof>")
            );
        }
    }
    "identical lines, different bytes".to_string()
}

fn run(case: &Case) -> Result<(), Failure> {
    let fail = |category: &str, detail: String| Failure {
        category: category.to_string(),
        detail,
    };
    match &case.check {
        Check::Format {
            input,
            golden,
            name,
            ty,
            strip_slashes,
            shorten,
        } => {
            let data = std::fs::read(input).map_err(|e| fail("io", e.to_string()))?;
            let want = std::fs::read(golden).map_err(|e| fail("io", e.to_string()))?;
            let text = String::from_utf8(data).map_err(|_| fail("not utf-8", String::new()))?;
            let mut f = parse_as_with(name, &text, *ty, case.buildtools)
                .map_err(|e| fail("parse error", e.to_string()))?;
            let rewriter = Rewriter {
                strip_label_leading_slashes: *strip_slashes,
                shorten_absolute_labels_to_relative: *shorten,
                buildtools: case.buildtools,
                ..Rewriter::default()
            };
            rewriter.rewrite(&mut f.file, f.ty);
            let got = print(&f);
            if got.as_bytes() != want.as_slice() {
                let want = String::from_utf8_lossy(&want);
                return Err(fail(
                    &format!("output differs ({})", ty_name(*ty)),
                    first_difference(&got, &want),
                ));
            }
            Ok(())
        }
        Check::SyntaxError { input, name, ty } => {
            let data = std::fs::read(input).map_err(|e| fail("io", e.to_string()))?;
            let text = String::from_utf8_lossy(&data);
            match parse_as_with(name, &text, *ty, case.buildtools) {
                Ok(_) => Err(fail("no syntax error", String::new())),
                Err(_) => Ok(()),
            }
        }
    }
}

/// The file type a report groups a case under: its parser, with the file names
/// whose type differs between buildtools commits shown, and whether the case
/// expects a syntax error.
fn type_label(case: &Case) -> String {
    let (name, ty, error) = match &case.check {
        Check::Format { name, ty, .. } => (name, ty, ""),
        Check::SyntaxError { name, ty, .. } => (name, ty, ", syntax error"),
    };
    let base = name.rsplit('/').next().unwrap_or(name);
    let ty = ty_name(*ty);
    match base {
        "REPO.bazel" | "VENDOR.bazel" => format!("{ty} ({base}{error})"),
        b if b.ends_with(".build.bazel") => format!("{ty} (*.build.bazel{error})"),
        _ if !error.is_empty() => format!("{ty} ({})", &error[2..]),
        _ => ty.to_string(),
    }
}

/// Prints pass counts per mutation kind and per file type for the cases of `set`
/// at `buildtools`.
fn report_groups(set: &str, buildtools: Buildtools, cases: &[Case], passed: &BTreeSet<String>) {
    let mut by_kind: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    let mut by_type: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    for c in cases
        .iter()
        .filter(|c| c.id.starts_with(set) && c.buildtools == buildtools)
    {
        let ok = usize::from(passed.contains(&c.id));
        for k in &c.kinds {
            let e = by_kind.entry(k.clone()).or_default();
            e.0 += ok;
            e.1 += 1;
        }
        let e = by_type.entry(type_label(c)).or_default();
        e.0 += ok;
        e.1 += 1;
    }
    let at = id_suffix(buildtools);
    for (what, map) in [("kind", &by_kind), ("file type", &by_type)] {
        for (k, (ok, total)) in map {
            eprintln!("    {set}{at} {what} {k}: {ok}/{total} pass");
        }
    }
}

#[test]
fn formatter_corpus() {
    let started = Instant::now();
    let passing_path = root().join("passing.txt");
    let listed: BTreeSet<String> = std::fs::read_to_string(&passing_path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect();

    let full = std::env::var_os("ORION_BUILDFILE_SETS").map(PathBuf::from);
    let sets_dir = full.clone().unwrap_or_else(root);
    let mut cases = buildtools_cases("testdata", Buildtools::At2eb4fcc);
    cases.extend(buildtools_cases(
        &format!("testdata-{EAA4_COMMIT}"),
        Buildtools::AtEaa4d125,
    ));
    for set in SETS {
        cases.extend(set_cases(&sets_dir, set));
    }
    for set in FIXED_SETS {
        cases.extend(set_cases(&root(), set));
    }

    let mut passed: BTreeSet<String> = BTreeSet::new();
    let mut failures: Vec<(String, Failure)> = Vec::new();
    for case in &cases {
        let outcome = std::panic::catch_unwind(|| run(case)).unwrap_or_else(|p| {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            Err(Failure {
                category: "panic".to_string(),
                detail: msg,
            })
        });
        match outcome {
            Ok(()) => {
                passed.insert(case.id.clone());
            }
            Err(f) => failures.push((case.id.clone(), f)),
        }
    }

    for suite in ["buildtools/", "corpus/", "mutants/", "regressions/"] {
        for buildtools in [Buildtools::At2eb4fcc, Buildtools::AtEaa4d125] {
            let ids: Vec<&String> = cases
                .iter()
                .filter(|c| c.id.starts_with(suite) && c.buildtools == buildtools)
                .map(|c| &c.id)
                .collect();
            if ids.is_empty() {
                continue;
            }
            let ok = ids.iter().filter(|id| passed.contains(**id)).count();
            let commit = match buildtools {
                Buildtools::At2eb4fcc => DEFAULT_COMMIT,
                Buildtools::AtEaa4d125 => EAA4_COMMIT,
            };
            eprintln!("{suite} at {commit}: {ok}/{} pass", ids.len());
        }
    }
    for buildtools in [Buildtools::At2eb4fcc, Buildtools::AtEaa4d125] {
        report_groups("mutants/", buildtools, &cases, &passed);
    }
    let mut by_category: std::collections::BTreeMap<String, Vec<&(String, Failure)>> =
        Default::default();
    for f in &failures {
        by_category.entry(f.1.category.clone()).or_default().push(f);
    }
    // ORION_BUILDFILE_ALL_FAILURES lists every failure rather than five per category.
    let shown = if std::env::var_os("ORION_BUILDFILE_ALL_FAILURES").is_some() {
        usize::MAX
    } else {
        5
    };
    for (category, list) in &by_category {
        eprintln!("{category}: {} failing", list.len());
        for (id, f) in list.iter().take(shown) {
            eprintln!("    {id}: {}", f.detail);
        }
    }
    eprintln!("ran {} cases in {:.2?}", cases.len(), started.elapsed());

    if let Some(path) = std::env::var_os("ORION_BUILDFILE_RESULTS") {
        write_results(Path::new(&path), &cases, &failures);
    }

    if std::env::var_os("ORION_UPDATE_PASSING").is_some() {
        assert!(
            full.is_none(),
            "ORION_UPDATE_PASSING lists the committed sets; unset ORION_BUILDFILE_SETS"
        );
        let mut text = String::from(
            "# Cases that pass and must keep passing; regenerate with ORION_UPDATE_PASSING=1.\n",
        );
        for id in &passed {
            text.push_str(id);
            text.push('\n');
        }
        std::fs::write(&passing_path, text).unwrap();
        eprintln!("wrote {} cases to {}", passed.len(), passing_path.display());
        return;
    }

    let newly: Vec<&String> = passed.iter().filter(|id| !listed.contains(*id)).collect();
    if !newly.is_empty() {
        eprintln!(
            "{} cases pass that passing.txt does not list; run with ORION_UPDATE_PASSING=1 to add them",
            newly.len()
        );
    }
    let ids: BTreeSet<&String> = cases.iter().map(|c| &c.id).collect();
    let missing: Vec<&String> = listed.iter().filter(|id| !ids.contains(id)).collect();
    assert!(
        missing.is_empty(),
        "cases listed in passing.txt do not exist:\n{}",
        missing
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let regressed: Vec<&String> = listed.iter().filter(|id| !passed.contains(*id)).collect();
    assert!(
        regressed.is_empty(),
        "cases listed in passing.txt now fail:\n{}",
        regressed
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// `s` as a JSON string literal.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `path` relative to the repository root when it lies inside it.
fn display_path(path: &Path) -> String {
    let rel = path.strip_prefix(repo_root()).unwrap_or(path);
    rel.to_string_lossy().into_owned()
}

/// Writes the outcome of every case to `path` in the format the module docs give.
fn write_results(path: &Path, cases: &[Case], failures: &[(String, Failure)]) {
    let failed: std::collections::BTreeMap<&str, &Failure> =
        failures.iter().map(|(id, f)| (id.as_str(), f)).collect();
    let rows: Vec<String> = cases
        .iter()
        .map(|c| {
            let (input, golden) = match &c.check {
                Check::Format { input, golden, .. } => (display_path(input), display_path(golden)),
                Check::SyntaxError { input, .. } => (display_path(input), String::new()),
            };
            let failure = failed.get(c.id.as_str());
            let kinds: Vec<String> = c.kinds.iter().map(|k| json_string(k)).collect();
            format!(
                "{{\"id\": {}, \"gating\": {}, \"status\": \"{}\", \"category\": {}, \"detail\": {}, \"input\": {}, \"golden\": {}, \"kinds\": [{}]}}",
                json_string(&c.id),
                true,
                if failure.is_some() { "fail" } else { "pass" },
                json_string(failure.map_or("", |f| f.category.as_str())),
                json_string(failure.map_or("", |f| f.detail.as_str())),
                json_string(&input),
                json_string(&golden),
                kinds.join(", "),
            )
        })
        .collect();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let text = format!("{{\"cases\": [\n{}\n]}}\n", rows.join(",\n"));
    std::fs::write(path, text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}
