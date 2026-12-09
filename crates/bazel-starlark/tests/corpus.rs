//! The formatter parity corpus in `orion/parity/buildfile/`: every case formats an
//! input with a builtin profile and compares the bytes with what buildtools'
//! `build.Format` produces at the profile's commit. Every builtin profile that
//! reproduces a synced buildtools commit (`crates/starlark-cst/tools/buildtools.json`,
//! oldest first, the oldest being the default commit) runs; case ids of every
//! commit but the default end in `@<commit>` (its first 12 hex digits).
//!
//! Suites:
//!
//! - `buildtools/testdata`: buildtools' own `build/testdata` pairs at the default
//!   commit (2eb4fccefb52), run the way its `print_test.go` runs them (each golden
//!   is idempotent under the parsers its name allows, each `.in` formats to its
//!   goldens, BUILD goldens survive `.bzl` formatting and `.bzl` goldens format to
//!   BUILD goldens, `.error` files fail to parse), including the flags its tests
//!   set for `.stripslashes.` and `050.` cases.
//! - `buildtools/testdata-<commit>`: the same at a later commit, the way the later
//!   `print_test.go` runs them: goldens are idempotent only under their own parser
//!   (`.build.golden` BUILD, `.bzl.golden` `.bzl`), a plain `.golden` is the output
//!   of all three parsers, `.default.golden` of the default one, and case 077
//!   (sorted only as `.bzl`) skips the BUILD/`.bzl` cross checks.
//! - `corpus` (real files), `mutants` (real files mutated to undo what the formatter
//!   does) and `regressions` (minimised reproductions of fixed port bugs): sets
//!   described by their `manifest.tsv` (see `orion/parity/buildfile/sets.py`). A
//!   case `<name>` formats `<name>.in`, parsed as `build.Parse` parses `<name>`, and
//!   compares it with its golden, or with the input itself when buildtools leaves it
//!   unchanged, or expects a syntax error. Every case runs at every commit that has
//!   a column in its manifest.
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

use std::sync::Arc;

use bazel_starlark::{FileType, Profile, parse_as_with, print, profiles, rewrite};

/// The repository root, read when the test runs: cargo sets `CARGO_MANIFEST_DIR`
/// for test binaries, and a Bazel-run test starts at the root of its runfiles.
/// Never `env!`, which would embed the build path in the binary.
fn repo_root() -> PathBuf {
    match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => Path::new(&dir).join("../.."),
        None => std::env::current_dir().unwrap(),
    }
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
    /// The profile to format with, and its commit.
    profile: Arc<Profile>,
    commit: String,
    /// The mutation kinds of a mutant, for the report.
    kinds: Vec<String>,
    check: Check,
}

/// The synced buildtools commits, oldest (the default) first, from the ledger.
fn commits() -> Vec<String> {
    let path = repo_root().join("crates/starlark-cst/tools/buildtools.json");
    let ledger: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    ledger["synced"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["commit"].as_str().unwrap()[..12].to_string())
        .collect()
}

/// The builtin profile of each synced commit, in ledger order.
fn commit_profiles() -> Vec<(String, Arc<Profile>)> {
    commits()
        .into_iter()
        .filter_map(|c| {
            let p = profiles::buildtools().find(|p| p.buildtools.starts_with(&c))?;
            Some((c, p.clone()))
        })
        .collect()
}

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
    ty.name()
}

/// The suffix of the ids of cases at `commit`.
fn id_suffix(commit: &str, default: &str) -> String {
    if commit == default {
        String::new()
    } else {
        format!("@{commit}")
    }
}

/// The cases of buildtools' `build/testdata` of `commit`, as that commit's
/// `print_test.go` runs them (see the module docs): `testdata` for the default
/// commit, `testdata-<commit>` for the others. None when the directory is
/// missing.
fn buildtools_cases(commit: &str, default: &str, profile: &Arc<Profile>) -> Option<Vec<Case>> {
    let legacy = commit == default;
    let dir_name = if legacy {
        "testdata".to_string()
    } else {
        format!("testdata-{commit}")
    };
    let dir = root().join("buildtools").join(dir_name);
    if !dir.is_dir() {
        return None;
    }
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("buildtools testdata")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let exists = |n: &str| dir.join(n).exists();
    let suffix = id_suffix(commit, default);
    let mut cases = Vec::new();
    let mut format = |suite: &str, input: &str, golden: &str, ty: FileType| {
        let id = format!(
            "buildtools/{suite}/{input}->{golden}@{}{suffix}",
            ty_name(ty)
        );
        cases.push(Case {
            id,
            profile: profile.clone(),
            commit: commit.to_string(),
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
    let irreversible = |prefix: &str| !legacy && prefix == "077";

    for n in names.iter().filter(|n| n.ends_with(".golden")) {
        if !legacy {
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
        if !legacy {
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
                profile: profile.clone(),
                commit: commit.to_string(),
                kinds: Vec::new(),
                check: Check::SyntaxError {
                    input: dir.join(n),
                    name: "testdata/x".to_string(),
                    ty,
                },
            });
        }
    }
    Some(cases)
}

/// The cases of a set directory (see `orion/parity/buildfile/sets.py`): each case
/// of its `manifest.tsv` at each commit with a column, with that commit's
/// profile.
fn set_cases(
    sets: &Path,
    set: &str,
    profiles: &[(String, Arc<Profile>)],
    default: &str,
) -> Vec<Case> {
    let dir = sets.join(set);
    let manifest = std::fs::read_to_string(dir.join("manifest.tsv"))
        .unwrap_or_else(|e| panic!("{}: {e}", dir.join("manifest.tsv").display()));
    let mut lines = manifest.lines();
    let header: Vec<&str> = lines.next().unwrap_or_default().split('\t').collect();
    assert_eq!(
        header.get(..3),
        Some(&["# case", "seed", "kinds"][..]),
        "{set}: manifest.tsv has no column header"
    );
    let columns = &header[3..];
    let mut cases = Vec::new();
    for line in lines {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(
            fields.len(),
            header.len(),
            "malformed manifest row {line:?}"
        );
        let name = fields[0];
        let kinds: Vec<String> = match fields[2] {
            "-" => Vec::new(),
            k => k.split(',').map(str::to_string).collect(),
        };
        for (commit, cell) in columns.iter().zip(&fields[3..]) {
            let Some((_, profile)) = profiles.iter().find(|(c, _)| c == commit) else {
                panic!("{set}: column {commit} has no builtin profile");
            };
            let input = dir.join(format!("{name}.in"));
            let ty = profile.file_type(name);
            let id = format!("{set}/{name}{}", id_suffix(commit, default));
            let golden = match *cell {
                "unchanged" => input.clone(),
                "golden" => dir.join(format!("{name}.golden")),
                "error" => {
                    cases.push(Case {
                        id,
                        profile: profile.clone(),
                        commit: commit.to_string(),
                        kinds: kinds.clone(),
                        check: Check::SyntaxError {
                            input,
                            name: name.to_string(),
                            ty,
                        },
                    });
                    continue;
                }
                c if c.starts_with("golden:") => {
                    dir.join(format!("{name}.{}.golden", &c["golden:".len()..]))
                }
                c => panic!("unknown cell {c:?} of {set}/{name} at {commit}"),
            };
            cases.push(Case {
                id,
                profile: profile.clone(),
                commit: commit.to_string(),
                kinds: kinds.clone(),
                check: Check::Format {
                    input,
                    golden,
                    ty,
                    name: name.to_string(),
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
            let mut profile = case.profile.clone();
            if *strip_slashes || *shorten {
                let p = Arc::make_mut(&mut profile);
                p.tables.strip_label_leading_slashes = *strip_slashes;
                p.tables.shorten_absolute_labels_to_relative = *shorten;
            }
            let mut f = parse_as_with(name, &text, *ty, profile)
                .map_err(|e| fail("parse error", e.to_string()))?;
            rewrite(&mut f.file, f.ty, &f.profile);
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
            match parse_as_with(name, &text, *ty, case.profile.clone()) {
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
/// at `commit`.
fn report_groups(
    set: &str,
    commit: &str,
    default: &str,
    cases: &[Case],
    passed: &BTreeSet<String>,
) {
    let mut by_kind: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    let mut by_type: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    for c in cases
        .iter()
        .filter(|c| c.id.starts_with(set) && c.commit == commit)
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
    let at = id_suffix(commit, default);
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
    let profiles = commit_profiles();
    let default = profiles[0].0.clone();
    let mut cases = Vec::new();
    for (commit, profile) in &profiles {
        match buildtools_cases(commit, &default, profile) {
            Some(c) => cases.extend(c),
            None => eprintln!("buildtools/ at {commit}: no testdata"),
        }
    }
    for set in SETS {
        cases.extend(set_cases(&sets_dir, set, &profiles, &default));
    }
    for set in FIXED_SETS {
        cases.extend(set_cases(&root(), set, &profiles, &default));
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
        for (commit, profile) in &profiles {
            let ids: Vec<&String> = cases
                .iter()
                .filter(|c| c.id.starts_with(suite) && c.commit == *commit)
                .map(|c| &c.id)
                .collect();
            if ids.is_empty() {
                continue;
            }
            let ok = ids.iter().filter(|id| passed.contains(**id)).count();
            eprintln!(
                "{suite} at {commit} ({}): {ok}/{} pass",
                profile.name,
                ids.len()
            );
        }
    }
    for (commit, _) in &profiles {
        report_groups("mutants/", commit, &default, &cases, &passed);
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
