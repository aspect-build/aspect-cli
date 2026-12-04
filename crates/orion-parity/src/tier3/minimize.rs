//! Delta minimisation of a finding: the smallest input, found by trial, that
//! still shows the finding's primary difference.
//!
//! Three levels, each a greedy reduction ([`reduce`]) of the previous level's
//! result:
//!
//! 1. ops: drop whole ops of the step, replaying the rest in order (an op
//!    whose base a dropped op made goes with it, see [`mutations::apply`]);
//! 2. files: revert whole changed files to the checkout's content;
//! 3. lines: in each written file, drop single line insertions and deletions
//!    of its traced edit script against the checkout's content (all of a new file's
//!    lines are insertions).
//!
//! The arguments an op appends to the invocation (a partial run's) go with
//! the op at level 1 and are kept through levels 2 and 3.
//!
//! The ops a minimised input keeps are the ops whose edits survive all three
//! levels: an op that made a line insertion or deletion still in the input,
//! or created or deleted a file the input still creates or deletes, and the
//! op whose arguments the input keeps. Level 1 keeps an op whose file a
//! later op built on, since the later op applies only on that file as it
//! left it; levels 2 and 3 may still strip its lines, and then it is not one
//! of them. Each line edit's op is traced
//! through the ops' edit scripts ([`Owned`]).
//!
//! Every trial runs both engines, so the whole minimisation is held to a
//! budget of trials; on running out it returns the smallest input so far,
//! marked cut short. A candidate that cannot show any difference (no op of
//! it applies, or it changes nothing) is refused without a trial.

use std::collections::{BTreeMap, BTreeSet};

use super::mutations::{self, Applied, Op};
use super::view::Source;
use crate::tier2::patch::{self, Op as Edit};

/// A tree's changes against the checkout: new content, or `None` for a
/// deletion.
pub type Changes = BTreeMap<String, Option<String>>;

/// What minimisation kept.
pub struct Minimised {
    pub changes: Changes,
    /// The arguments the minimised input appends to the invocation.
    pub args: Vec<String>,
    /// The labels of the ops whose edits the minimised input keeps, in
    /// order.
    pub ops: Vec<String>,
    pub trials: usize,
    /// Whether a reduction stopped for want of a trial, so a smaller input
    /// may still show the difference.
    pub cut_short: bool,
}

/// Minimises `ops` while `still` holds for a tree's changes and the
/// arguments appended to the invocation, in at most `budget` trials.
pub fn minimise(
    src: &Source,
    ops: &[Op],
    budget: usize,
    still: &mut dyn FnMut(&Changes, &[String]) -> bool,
) -> Minimised {
    let mut remaining = Budget {
        left: budget,
        ran_out: false,
    };
    let keep = reduce(
        ops.len(),
        &mut |mask, spend| {
            let kept: Vec<&Op> = ops
                .iter()
                .zip(mask)
                .filter(|(_, k)| **k)
                .map(|(o, _)| o)
                .collect();
            let a = mutations::apply(src, &kept);
            a.applied.contains(&true) && spend() && still(&a.changes, &a.args)
        },
        &mut remaining,
    );
    let kept: Vec<&Op> = ops
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(o, _)| o)
        .collect();
    let Applied {
        mut changes,
        args,
        applied,
    } = mutations::apply(src, &kept);
    let kept: Vec<&Op> = kept
        .into_iter()
        .zip(applied)
        .filter(|(_, a)| *a)
        .map(|(o, _)| o)
        .collect();
    let owned = Owned::trace(src, &kept);
    let mut survivors: BTreeSet<usize> = kept
        .iter()
        .rposition(|o| !o.args.is_empty())
        .into_iter()
        .collect();

    let paths: Vec<String> = changes.keys().cloned().collect();
    let keep = reduce(
        paths.len(),
        &mut |mask, spend| {
            let trial: Changes = paths
                .iter()
                .zip(mask)
                .filter(|(_, k)| **k)
                .map(|(p, _)| (p.clone(), changes[p].clone()))
                .collect();
            (!trial.is_empty() || !args.is_empty()) && spend() && still(&trial, &args)
        },
        &mut remaining,
    );
    changes.retain(|p, _| keep[paths.binary_search(p).expect("listed")]);

    for path in changes.keys().cloned().collect::<Vec<_>>() {
        let Some(new) = changes[&path].clone() else {
            continue;
        };
        let old = src.read(&path).unwrap_or_default();
        let (a, b) = (patch::lines(old.as_bytes()), patch::lines(new.as_bytes()));
        let (script, owners) = owned.script(&path, a.len());
        let units: Vec<usize> = (0..script.len())
            .filter(|i| script[*i] != Edit::Keep)
            .collect();
        let rebuild = |mask: &[bool]| -> String {
            let kept: Vec<bool> = {
                let mut k = vec![true; script.len()];
                for (u, m) in units.iter().zip(mask) {
                    k[*u] = *m;
                }
                k
            };
            let (mut i, mut j) = (0, 0);
            let mut out = Vec::new();
            for (op, keep) in script.iter().zip(&kept) {
                match op {
                    Edit::Keep => {
                        out.extend_from_slice(a[i]);
                        i += 1;
                        j += 1;
                    }
                    Edit::Del => {
                        if !keep {
                            out.extend_from_slice(a[i]);
                        }
                        i += 1;
                    }
                    Edit::Add => {
                        if *keep {
                            out.extend_from_slice(b[j]);
                        }
                        j += 1;
                    }
                }
            }
            String::from_utf8(out).expect("lines of UTF-8 text")
        };
        let base = changes.clone();
        let keep = reduce(
            units.len(),
            &mut |mask, spend| {
                let mut trial = base.clone();
                let text = rebuild(mask);
                if src.files.contains(&path) && text == old {
                    trial.remove(&path);
                } else {
                    trial.insert(path.clone(), Some(text));
                }
                (!trial.is_empty() || !args.is_empty()) && spend() && still(&trial, &args)
            },
            &mut remaining,
        );
        survivors.extend(
            units
                .iter()
                .zip(&keep)
                .filter(|(_, k)| **k)
                .filter_map(|(u, _)| owners[*u]),
        );
        let text = rebuild(&keep);
        if src.files.contains(&path) && text == old {
            changes.remove(&path);
        } else {
            changes.insert(path, Some(text));
        }
    }
    for (path, content) in &changes {
        if content.is_some() != src.files.contains(path) {
            survivors.extend(owned.existence.get(path));
        }
    }
    Minimised {
        changes,
        args,
        ops: kept
            .iter()
            .enumerate()
            .filter(|(i, _)| survivors.contains(i))
            .map(|(_, o)| o.label.clone())
            .collect(),
        trials: budget - remaining.left,
        cut_short: remaining.ran_out,
    }
}

/// Where a line of a traced file came from.
#[derive(Clone, Copy)]
enum Origin {
    /// The checkout's line of that index.
    Checkout(usize),
    /// Inserted by the op of that index.
    Op(usize),
}

/// Which op made each change of an input that ops built in order: each line
/// inserted or deleted, and each file created or deleted.
struct Owned {
    /// Each traced file's lines, or `None` once deleted.
    lines: BTreeMap<String, Option<Vec<(String, Origin)>>>,
    /// The op that deleted each of a file's checkout lines, by index.
    deleted: BTreeMap<String, BTreeMap<usize, usize>>,
    /// The op that last created or deleted each file.
    existence: BTreeMap<String, usize>,
}

impl Owned {
    /// Traces `ops`, every one of which applies, in order on the checkout:
    /// each op's edit to a file is its line edit script against the file as
    /// the ops before it left it.
    fn trace(src: &Source, ops: &[&Op]) -> Owned {
        let mut o = Owned {
            lines: BTreeMap::new(),
            deleted: BTreeMap::new(),
            existence: BTreeMap::new(),
        };
        for (k, op) in ops.iter().enumerate() {
            for (path, new) in &op.edits {
                let cur = o.lines.entry(path.clone()).or_insert_with(|| {
                    src.read(path).map(|t| {
                        patch::lines(t.as_bytes())
                            .into_iter()
                            .enumerate()
                            .map(|(i, l)| (text(l), Origin::Checkout(i)))
                            .collect()
                    })
                });
                let deleted = o.deleted.entry(path.clone()).or_default();
                let old = match cur.take() {
                    Some(old) => old,
                    None => {
                        if new.is_some() {
                            o.existence.insert(path.clone(), k);
                        }
                        Vec::new()
                    }
                };
                let Some(new) = new else {
                    for (_, origin) in &old {
                        if let Origin::Checkout(i) = origin {
                            deleted.insert(*i, k);
                        }
                    }
                    o.existence.insert(path.clone(), k);
                    continue;
                };
                let a: Vec<&[u8]> = old.iter().map(|(l, _)| l.as_bytes()).collect();
                let b = patch::lines(new.as_bytes());
                let mut lines = Vec::with_capacity(b.len());
                let (mut i, mut j) = (0, 0);
                for e in patch::script(&a, &b) {
                    match e {
                        Edit::Keep => {
                            lines.push(old[i].clone());
                            i += 1;
                            j += 1;
                        }
                        Edit::Del => {
                            if let Origin::Checkout(c) = old[i].1 {
                                deleted.insert(c, k);
                            }
                            i += 1;
                        }
                        Edit::Add => {
                            lines.push((text(b[j]), Origin::Op(k)));
                            j += 1;
                        }
                    }
                }
                *cur = Some(lines);
            }
        }
        o
    }

    /// The edit script from the checkout's `checkout` lines of `path` to its
    /// traced lines, with the op that made each insertion and deletion.
    fn script(&self, path: &str, checkout: usize) -> (Vec<Edit>, Vec<Option<usize>>) {
        let deleted = self.deleted.get(path);
        let owner = |i: usize| deleted.and_then(|d| d.get(&i).copied());
        let mut script = Vec::new();
        let mut owners = Vec::new();
        let mut next = 0;
        for (_, origin) in self.lines.get(path).into_iter().flatten().flatten() {
            match *origin {
                Origin::Checkout(i) => {
                    for d in next..i {
                        script.push(Edit::Del);
                        owners.push(owner(d));
                    }
                    script.push(Edit::Keep);
                    owners.push(None);
                    next = i + 1;
                }
                Origin::Op(k) => {
                    script.push(Edit::Add);
                    owners.push(Some(k));
                }
            }
        }
        for d in next..checkout {
            script.push(Edit::Del);
            owners.push(owner(d));
        }
        (script, owners)
    }
}

fn text(line: &[u8]) -> String {
    String::from_utf8(line.to_vec()).expect("lines of UTF-8 text")
}

/// The trials a minimisation has left, and whether a reduction stopped for
/// want of one.
pub struct Budget {
    pub left: usize,
    pub ran_out: bool,
}

/// Greedy reduction of `n` units: tries dropping chunks of the kept units,
/// halving the chunk size down to one, and repeats single-unit passes until
/// one drops nothing. Returns the mask of kept units; `test` sees each
/// candidate mask and says whether it still shows the finding. A test that
/// runs the engines first calls `spend`, which takes one of `budget`, or,
/// when none is left, marks the budget run out and answers false; the
/// reduction then stops there. A test that refuses a candidate without
/// running them costs nothing.
pub fn reduce(
    n: usize,
    test: &mut dyn FnMut(&[bool], &mut dyn FnMut() -> bool) -> bool,
    budget: &mut Budget,
) -> Vec<bool> {
    let mut keep = vec![true; n];
    if n == 0 {
        return keep;
    }
    let mut chunk = n.div_ceil(2);
    loop {
        let kept: Vec<usize> = (0..n).filter(|i| keep[*i]).collect();
        let mut dropped = false;
        for group in kept.chunks(chunk) {
            let mut trial = keep.clone();
            for i in group {
                trial[*i] = false;
            }
            let mut spend = || {
                if budget.left == 0 {
                    budget.ran_out = true;
                    return false;
                }
                budget.left -= 1;
                true
            };
            if test(&trial, &mut spend) {
                keep = trial;
                dropped = true;
            }
            if budget.ran_out {
                return keep;
            }
        }
        if chunk > 1 {
            chunk = chunk.div_ceil(2);
        } else if !dropped {
            return keep;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduces_to_the_needed_units() {
        let mut budget = Budget {
            left: 1000,
            ran_out: false,
        };
        let keep = reduce(10, &mut |m, spend| spend() && m[3] && m[7], &mut budget);
        assert_eq!(
            keep.iter()
                .enumerate()
                .filter(|(_, k)| **k)
                .map(|(i, _)| i)
                .collect::<Vec<_>>(),
            [3, 7]
        );
        assert!(!budget.ran_out);
        let mut budget = Budget {
            left: 2,
            ran_out: false,
        };
        let keep = reduce(10, &mut |_, spend| spend(), &mut budget);
        assert_eq!((budget.left, budget.ran_out), (0, false));
        assert!(keep.iter().all(|k| !*k));
        let mut budget = Budget {
            left: 1,
            ran_out: false,
        };
        let keep = reduce(10, &mut |_, spend| spend(), &mut budget);
        assert_eq!((budget.left, budget.ran_out), (0, true));
        assert_eq!(keep.iter().filter(|k| !**k).count(), 5);
        let mut budget = Budget {
            left: 0,
            ran_out: false,
        };
        let keep = reduce(4, &mut |m, spend| !m[0] && spend(), &mut budget);
        assert!(keep.iter().all(|k| *k));
        assert!(budget.ran_out);
        let mut budget = Budget {
            left: 0,
            ran_out: false,
        };
        let keep = reduce(4, &mut |_, _| false, &mut budget);
        assert!(keep.iter().all(|k| *k));
        assert!(!budget.ran_out);
    }

    #[test]
    fn a_minimisation_that_uses_its_last_trial_and_finishes_is_not_cut_short() {
        let tmp = tempfile::tempdir().unwrap();
        let src =
            Source::load(tmp.path().to_path_buf(), &["go".into()], "gazelle-v2", &[]).unwrap();
        let ops = vec![Op {
            label: "add-file".into(),
            edits: vec![("n.go".into(), Some("package n\n".into()))],
            bases: vec![("n.go".into(), None)],
            args: vec![],
        }];
        let mut still = |c: &Changes, _: &[String]| c.contains_key("n.go");
        let needed = minimise(&src, &ops, 500, &mut still).trials;
        // Only dropping the file's one line runs the engines: dropping the op
        // applies nothing and dropping the file changes nothing.
        assert_eq!(needed, 1);
        let m = minimise(&src, &ops, needed, &mut still);
        assert_eq!(m.trials, needed);
        assert!(!m.cut_short);
        assert!(minimise(&src, &ops, needed - 1, &mut still).cut_short);
    }

    #[test]
    fn candidates_that_change_nothing_cost_no_trial() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.go"), "package a\n").unwrap();
        let src =
            Source::load(tmp.path().to_path_buf(), &["go".into()], "gazelle-v2", &[]).unwrap();
        let ops = vec![Op {
            label: "remove-file".into(),
            edits: vec![("a.go".into(), None)],
            bases: vec![("a.go".into(), Some("package a\n".into()))],
            args: vec![],
        }];
        let mut still = |c: &Changes, _: &[String]| c.get("a.go") == Some(&None);
        let m = minimise(&src, &ops, 1, &mut still);
        assert_eq!((m.trials, m.cut_short), (0, false));
        assert_eq!(m.ops, ["remove-file"]);
        assert_eq!(m.changes, Changes::from([("a.go".to_string(), None)]));
    }

    #[test]
    fn minimises_ops_files_and_lines() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.go"), "package a\n\nfunc A() {}\n").unwrap();
        let src =
            Source::load(tmp.path().to_path_buf(), &["go".into()], "gazelle-v2", &[]).unwrap();
        let ops = vec![
            Op {
                label: "noise".into(),
                edits: vec![("n.go".into(), Some("package n\n".into()))],
                bases: vec![("n.go".into(), None)],
                args: vec![],
            },
            Op {
                label: "cause".into(),
                edits: vec![
                    (
                        "a.go".into(),
                        Some("package a\n\nimport \"bad\"\nimport \"ok\"\n\nfunc A() {}\n".into()),
                    ),
                    ("b.go".into(), Some("package b\n".into())),
                ],
                bases: vec![
                    ("a.go".into(), Some("package a\n\nfunc A() {}\n".into())),
                    ("b.go".into(), None),
                ],
                args: vec![],
            },
        ];
        let mut still = |c: &Changes, _: &[String]| {
            c.get("a.go")
                .and_then(|x| x.as_deref())
                .is_some_and(|t| t.contains("\"bad\""))
        };
        let m = minimise(&src, &ops, 500, &mut still);
        assert_eq!(m.ops, ["cause"]);
        assert_eq!(
            m.changes,
            Changes::from([(
                "a.go".to_string(),
                Some("package a\n\nimport \"bad\"\nfunc A() {}\n".to_string())
            )])
        );
        assert!(m.trials > 0);
    }

    #[test]
    fn an_op_whose_lines_are_stripped_loses_its_label() {
        let tmp = tempfile::tempdir().unwrap();
        let build = "go_library(\n    name = \"a\",\n)\n";
        std::fs::write(tmp.path().join("BUILD.bazel"), build).unwrap();
        let src =
            Source::load(tmp.path().to_path_buf(), &["go".into()], "gazelle-v2", &[]).unwrap();
        let directive = format!("# gazelle:noise\n{build}");
        let edited = directive.replace("\"a\"", "\"bad\"");
        let ops = vec![
            Op {
                label: "add-directive".into(),
                edits: vec![("BUILD.bazel".into(), Some(directive.clone()))],
                bases: vec![("BUILD.bazel".into(), Some(build.into()))],
                args: vec![],
            },
            Op {
                label: "edit-attr".into(),
                edits: vec![("BUILD.bazel".into(), Some(edited))],
                bases: vec![("BUILD.bazel".into(), Some(directive))],
                args: vec![],
            },
        ];
        let mut still = |c: &Changes, _: &[String]| {
            c.get("BUILD.bazel")
                .and_then(|x| x.as_deref())
                .is_some_and(|t| t.contains("\"bad\"") && !t.contains("\"a\""))
        };
        let m = minimise(&src, &ops, 500, &mut still);
        assert_eq!(
            m.changes,
            Changes::from([(
                "BUILD.bazel".to_string(),
                Some(build.replace("\"a\"", "\"bad\""))
            )])
        );
        assert_eq!(m.ops, ["edit-attr"]);
    }

    #[test]
    fn an_op_on_a_file_a_dropped_op_made_goes_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        let src =
            Source::load(tmp.path().to_path_buf(), &["go".into()], "gazelle-v2", &[]).unwrap();
        let made = "package n\n";
        let ops = vec![
            Op {
                label: "add-file".into(),
                edits: vec![("n.go".into(), Some(made.into()))],
                bases: vec![("n.go".into(), None)],
                args: vec![],
            },
            Op {
                label: "edit-imports".into(),
                edits: vec![("n.go".into(), Some("package n\n\nimport \"bad\"\n".into()))],
                bases: vec![("n.go".into(), Some(made.into()))],
                args: vec![],
            },
        ];
        let a = mutations::apply(&src, &[&ops[1]]);
        assert!(a.changes.is_empty() && a.applied == [false]);
        let mut still = |c: &Changes, _: &[String]| {
            c.get("n.go")
                .and_then(|x| x.as_deref())
                .is_some_and(|t| t.contains("\"bad\""))
        };
        let m = minimise(&src, &ops, 500, &mut still);
        assert_eq!(m.ops, ["add-file", "edit-imports"]);
    }

    #[test]
    fn a_partial_run_goes_with_its_op() {
        let tmp = tempfile::tempdir().unwrap();
        let src =
            Source::load(tmp.path().to_path_buf(), &["go".into()], "gazelle-v2", &[]).unwrap();
        let partial = vec!["-index=lazy".to_string(), "-r=false".into(), "a".into()];
        let ops = vec![
            Op {
                label: "add-file".into(),
                edits: vec![("n.go".into(), Some("package n\n".into()))],
                bases: vec![("n.go".into(), None)],
                args: vec![],
            },
            Op {
                label: "partial-run".into(),
                edits: vec![],
                bases: vec![],
                args: partial.clone(),
            },
        ];
        let m = minimise(&src, &ops, 500, &mut |_, a: &[String]| !a.is_empty());
        assert_eq!(m.ops, ["partial-run"]);
        assert_eq!((m.changes, m.args), (Changes::new(), partial.clone()));
        let m = minimise(&src, &ops, 500, &mut |c: &Changes, _: &[String]| {
            c.contains_key("n.go")
        });
        assert_eq!(m.ops, ["add-file"]);
        assert!(m.args.is_empty());
    }
}
