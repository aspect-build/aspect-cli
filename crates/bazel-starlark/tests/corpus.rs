//! The formatter parity corpus in `orion/parity/buildfile/`: every case formats an
//! input and compares the bytes with a golden produced by buildtools.
//!
//! Two suites:
//!
//! - `buildtools/testdata`: buildtools' own `build/testdata` pairs, run the way its
//!   `print_test.go` runs them (each golden is idempotent under the parsers its name
//!   allows, each `.in` formats to its goldens, BUILD goldens survive `.bzl`
//!   formatting and `.bzl` goldens format to BUILD goldens, `.error` files fail to
//!   parse), including the flags its tests set for `.stripslashes.` and `050.` cases.
//! - `corpus`: real files, each `<name>.in` with a `<name>.golden` settled once by
//!   `settle.sh` with the Go oracle. The parser is chosen from `<name>` as
//!   `build.Parse` chooses it.
//!
//! `passing.txt` is a ratchet: every case listed there must pass, everything else is
//! reported without failing the test. Run with `ORION_UPDATE_PASSING=1` to rewrite
//! the list from the cases that pass now. No Go runs here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use bazel_starlark::{FileType, Rewriter, file_type, parse_as, print};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../orion/parity/buildfile")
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
    SyntaxError { input: PathBuf, ty: FileType },
}

struct Case {
    id: String,
    check: Check,
}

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
    }
}

fn buildtools_cases() -> Vec<Case> {
    let dir = root().join("buildtools/testdata");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("buildtools testdata")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let exists = |n: &str| dir.join(n).exists();
    let mut cases = Vec::new();
    let mut format = |suite: &str, input: &str, golden: &str, ty: FileType| {
        let id = format!("buildtools/{suite}/{input}->{golden}@{}", ty_name(ty));
        cases.push(Case {
            id,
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

    for n in names.iter().filter(|n| n.ends_with(".golden")) {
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
        let build = format!("{prefix}.build.golden");
        if exists(&build) {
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
                id: format!("buildtools/error/{n}@{}", ty_name(ty)),
                check: Check::SyntaxError {
                    input: dir.join(n),
                    ty,
                },
            });
        }
    }
    cases
}

fn collect_inputs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries {
        let p = e.unwrap().path();
        if p.is_dir() {
            collect_inputs(&p, out);
        } else if p.extension().is_some_and(|x| x == "in") {
            out.push(p);
        }
    }
}

fn corpus_cases() -> Vec<Case> {
    let dir = root().join("corpus");
    let mut inputs = Vec::new();
    collect_inputs(&dir, &mut inputs);
    inputs.sort();
    inputs
        .into_iter()
        .map(|input| {
            let rel = input
                .strip_prefix(&dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let name = rel[..rel.len() - 3].to_string();
            Case {
                id: format!("corpus/{name}"),
                check: Check::Format {
                    golden: dir.join(format!("{name}.golden")),
                    input,
                    ty: file_type(&name),
                    name,
                    strip_slashes: false,
                    shorten: false,
                },
            }
        })
        .collect()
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
            let mut f =
                parse_as(name, &text, *ty).map_err(|e| fail("parse error", e.to_string()))?;
            let rewriter = Rewriter {
                strip_label_leading_slashes: *strip_slashes,
                shorten_absolute_labels_to_relative: *shorten,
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
        Check::SyntaxError { input, ty } => {
            let data = std::fs::read(input).map_err(|e| fail("io", e.to_string()))?;
            let text = String::from_utf8_lossy(&data);
            match parse_as("testdata/x", &text, *ty) {
                Ok(_) => Err(fail("no syntax error", String::new())),
                Err(_) => Ok(()),
            }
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

    let mut cases = buildtools_cases();
    cases.extend(corpus_cases());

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

    for suite in ["buildtools/", "corpus/"] {
        let total = cases.iter().filter(|c| c.id.starts_with(suite)).count();
        let ok = passed.iter().filter(|c| c.starts_with(suite)).count();
        eprintln!("{suite}: {ok}/{total} pass");
    }
    let mut by_category: std::collections::BTreeMap<String, Vec<&(String, Failure)>> =
        Default::default();
    for f in &failures {
        by_category.entry(f.1.category.clone()).or_default().push(f);
    }
    for (category, list) in &by_category {
        eprintln!("{category}: {} failing", list.len());
        for (id, f) in list.iter().take(5) {
            eprintln!("    {id}: {}", f.detail);
        }
    }
    eprintln!("ran {} cases in {:.2?}", cases.len(), started.elapsed());

    if std::env::var_os("ORION_UPDATE_PASSING").is_some() {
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

    let newly: Vec<&String> = passed.difference(&listed).collect();
    if !newly.is_empty() {
        eprintln!(
            "{} cases pass that passing.txt does not list; run with ORION_UPDATE_PASSING=1 to add them",
            newly.len()
        );
    }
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
