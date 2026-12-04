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
//!    of its edit script against the checkout's content (all of a new file's
//!    lines are insertions).
//!
//! Every trial runs both engines, so the whole minimisation is held to a
//! budget of trials; on running out it returns the smallest input so far,
//! marked cut short.

use std::collections::BTreeMap;

use super::mutations::{self, Op};
use super::view::Source;
use crate::tier2::patch::{self, Op as Edit};

/// A tree's changes against the checkout: new content, or `None` for a
/// deletion.
pub type Changes = BTreeMap<String, Option<String>>;

/// What minimisation kept.
pub struct Minimised {
    pub changes: Changes,
    /// The labels of the ops level 1 kept that applied.
    pub ops: Vec<String>,
    pub trials: usize,
    /// Whether the budget ran out, so a smaller input may still show the
    /// difference.
    pub cut_short: bool,
}

/// Minimises `ops` while `still` holds, in at most `budget` trials.
pub fn minimise(
    src: &Source,
    ops: &[Op],
    budget: usize,
    still: &mut dyn FnMut(&Changes) -> bool,
) -> Minimised {
    let mut left = budget;
    let keep = reduce(
        ops.len(),
        &mut |mask| {
            let kept: Vec<&Op> = ops
                .iter()
                .zip(mask)
                .filter(|(_, k)| **k)
                .map(|(o, _)| o)
                .collect();
            let (changes, applied) = mutations::apply(src, &kept);
            applied.contains(&true) && still(&changes)
        },
        &mut left,
    );
    let kept: Vec<&Op> = ops
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(o, _)| o)
        .collect();
    let (mut changes, applied) = mutations::apply(src, &kept);
    let labels = kept
        .iter()
        .zip(applied)
        .filter(|(_, a)| *a)
        .map(|(o, _)| o.label.clone())
        .collect();

    let paths: Vec<String> = changes.keys().cloned().collect();
    let keep = reduce(
        paths.len(),
        &mut |mask| {
            let trial: Changes = paths
                .iter()
                .zip(mask)
                .filter(|(_, k)| **k)
                .map(|(p, _)| (p.clone(), changes[p].clone()))
                .collect();
            !trial.is_empty() && still(&trial)
        },
        &mut left,
    );
    changes.retain(|p, _| keep[paths.binary_search(p).expect("listed")]);

    for path in changes.keys().cloned().collect::<Vec<_>>() {
        let Some(new) = changes[&path].clone() else {
            continue;
        };
        let old = src.read(&path).unwrap_or_default();
        let (a, b) = (patch::lines(old.as_bytes()), patch::lines(new.as_bytes()));
        let script = patch::script(&a, &b);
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
            &mut |mask| {
                let mut trial = base.clone();
                let text = rebuild(mask);
                if src.files.contains(&path) && text == old {
                    trial.remove(&path);
                } else {
                    trial.insert(path.clone(), Some(text));
                }
                !trial.is_empty() && still(&trial)
            },
            &mut left,
        );
        let text = rebuild(&keep);
        if src.files.contains(&path) && text == old {
            changes.remove(&path);
        } else {
            changes.insert(path, Some(text));
        }
    }
    Minimised {
        changes,
        ops: labels,
        trials: budget - left,
        cut_short: left == 0,
    }
}

/// Greedy reduction of `n` units: tries dropping chunks of the kept units,
/// halving the chunk size down to one, and repeats single-unit passes until
/// one drops nothing. Returns the mask of kept units; `test` sees each
/// candidate mask and says whether it still shows the finding. Each test
/// costs one of `budget`.
pub fn reduce(n: usize, test: &mut dyn FnMut(&[bool]) -> bool, budget: &mut usize) -> Vec<bool> {
    let mut keep = vec![true; n];
    if n == 0 {
        return keep;
    }
    let mut chunk = n.div_ceil(2);
    loop {
        let kept: Vec<usize> = (0..n).filter(|i| keep[*i]).collect();
        let mut dropped = false;
        for group in kept.chunks(chunk) {
            if *budget == 0 {
                return keep;
            }
            *budget -= 1;
            let mut trial = keep.clone();
            for i in group {
                trial[*i] = false;
            }
            if test(&trial) {
                keep = trial;
                dropped = true;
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
        let mut budget = 1000;
        let keep = reduce(10, &mut |m| m[3] && m[7], &mut budget);
        assert_eq!(
            keep.iter()
                .enumerate()
                .filter(|(_, k)| **k)
                .map(|(i, _)| i)
                .collect::<Vec<_>>(),
            [3, 7]
        );
        let mut budget = 2;
        let keep = reduce(10, &mut |_| true, &mut budget);
        assert_eq!(budget, 0);
        assert!(keep.iter().filter(|k| !**k).count() <= 10);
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
            },
        ];
        let mut still = |c: &Changes| {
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
            },
            Op {
                label: "edit-imports".into(),
                edits: vec![("n.go".into(), Some("package n\n\nimport \"bad\"\n".into()))],
                bases: vec![("n.go".into(), Some(made.into()))],
            },
        ];
        let (changes, applied) = mutations::apply(&src, &[&ops[1]]);
        assert!(changes.is_empty() && applied == [false]);
        let mut still = |c: &Changes| {
            c.get("n.go")
                .and_then(|x| x.as_deref())
                .is_some_and(|t| t.contains("\"bad\""))
        };
        let m = minimise(&src, &ops, 500, &mut still);
        assert_eq!(m.ops, ["add-file", "edit-imports"]);
    }
}
