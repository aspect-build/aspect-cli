//! One tier-2 case end to end: the mutated input tree, the engine run on it,
//! and the comparison with the expected BUILD files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use super::fetch;
use super::inputs;
use super::invocation::REPO_CONFIG_ARG;
use super::kinds::KindInfo;
use super::manifest::{CHECKED_IN, CaseRecipe, RepoCases, fuzz_input_path};
use super::mutate::{self, BuildFile, Context, Mutation, RuleRef};
use super::patch::{self, Files};
use super::tree;
use crate::compare::{Mismatch, Shape, diff_build};
use crate::corpus::Oracle;
use crate::engine::{Engine, EngineInput, EngineOutput};

/// A repository at its pinned commit, read once and shared by its cases.
pub struct RepoTree {
    /// The read-only checkout in the cache.
    pub pristine: PathBuf,
    /// The directory name a case root gets: the repository's own name, as CI
    /// checks it out.
    pub root_name: String,
    /// The BUILD files Gazelle reads, with their inherited configuration.
    pub scan: Vec<BuildFile>,
    /// Every BUILD file in the tree, the expectation's starting point.
    pub build_files: Files,
    pub kinds: BTreeMap<String, KindInfo>,
    pub hand_written: BTreeSet<RuleRef>,
    /// The `-repo_config` file contents, when the invocation passes one.
    pub repo_config: Option<String>,
}

impl RepoTree {
    pub fn load(
        pristine: PathBuf,
        url: &str,
        kinds: BTreeMap<String, KindInfo>,
        hand_written: BTreeSet<RuleRef>,
        repo_config: bool,
    ) -> Result<RepoTree> {
        let root_name = url
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .rsplit('/')
            .next()
            .unwrap_or("repo")
            .to_string();
        let repo_config = if repo_config {
            Some(inputs::go_repository_config(&pristine)?)
        } else {
            None
        };
        Ok(RepoTree {
            scan: mutate::scan(&pristine)?,
            build_files: tree::build_files(&pristine)?,
            pristine,
            root_name,
            kinds,
            hand_written,
            repo_config,
        })
    }

    pub fn context(&self) -> Context<'_> {
        Context {
            kinds: &self.kinds,
            hand_written: &self.hand_written,
        }
    }

    fn text(&self, path: &str) -> Result<String> {
        let bytes = self
            .build_files
            .get(path)
            .with_context(|| format!("{path} is not a BUILD file of the checkout"))?;
        String::from_utf8(bytes.clone()).with_context(|| format!("{path} is not UTF-8"))
    }

    fn file(&self, path: &str) -> Result<&BuildFile> {
        self.scan
            .iter()
            .find(|f| f.path == path)
            .with_context(|| format!("{path} is not a BUILD file Gazelle reads"))
    }

    /// The files a mutation changes: new content, or `None` for a deletion.
    /// Fails when the mutation does not apply to `path`.
    pub fn mutate(
        &self,
        mutation: Mutation,
        path: Option<&str>,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let cx = self.context();
        let mut out = BTreeMap::new();
        match (mutation, path) {
            (Mutation::Noop, None) => {}
            (Mutation::Regenerate, None) => {
                for f in &self.scan {
                    if let Some(text) = mutate::remove_rules(&self.text(&f.path)?, f, &cx)? {
                        out.insert(f.path.clone(), Some(text));
                    }
                }
            }
            (Mutation::BlankAttributes | Mutation::RemoveRules, Some(p)) => {
                let f = self.file(p)?;
                let text = self.text(p)?;
                let got = if mutation == Mutation::BlankAttributes {
                    mutate::blank_attributes(&text, f, &cx)?
                } else {
                    mutate::remove_rules(&text, f, &cx)?
                };
                let Some(got) = got else {
                    bail!("{} does not apply to {p}", mutation.as_str());
                };
                out.insert(p.to_string(), Some(got));
            }
            (Mutation::RemoveBuildFile, Some(p)) => {
                if !mutate::removable(&self.text(p)?, self.file(p)?, &cx)? {
                    bail!("{p} may not be removed");
                }
                out.insert(p.to_string(), None);
            }
            (Mutation::Fuzz, _) => bail!("a fuzz case's input is its recorded patch"),
            _ => bail!("bad recipe: {} with path {path:?}", mutation.as_str()),
        }
        Ok(out)
    }

    /// The files a recorded case changes: [`RepoTree::mutate`] for a tier-2
    /// mutation, or for a tier-3 case its input patch
    /// ([`super::manifest::fuzz_input_path`] under `parity_dir`) applied to the
    /// checkout.
    pub fn recipe_changes(
        &self,
        parity_dir: &Path,
        repo: &str,
        cr: &CaseRecipe,
    ) -> Result<BTreeMap<String, Option<String>>> {
        if cr.mutation != Mutation::Fuzz {
            return self.mutate(cr.mutation, cr.path.as_deref());
        }
        let name = cr.path.as_deref().context("a fuzz case names its input")?;
        let rel = fuzz_input_path(repo, name);
        let path = parity_dir.join(&rel);
        let p = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        self.apply_input(&p)
            .with_context(|| format!("applying {rel}"))
    }

    /// The files an input patch changes, applied to the checkout: new content,
    /// or `None` for a deletion.
    pub fn apply_input(&self, input: &[u8]) -> Result<BTreeMap<String, Option<String>>> {
        let touched = patch::touched(input)?;
        let mut files = Files::new();
        for path in &touched {
            if let Ok(bytes) = fs::read(self.pristine.join(path)) {
                files.insert(path.clone(), bytes);
            }
        }
        patch::apply(&mut files, input)?;
        touched
            .into_iter()
            .map(|path| {
                let content = match files.remove(&path) {
                    Some(b) => {
                        Some(String::from_utf8(b).with_context(|| format!("{path} is not UTF-8"))?)
                    }
                    None => None,
                };
                Ok((path, content))
            })
            .collect()
    }
}

/// A digest of a mutation's result: FNV-1a 64 over each changed path and its
/// new content, in path order.
pub fn digest(changes: &BTreeMap<String, Option<String>>) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for (path, content) in changes {
        feed(path.as_bytes());
        feed(&[0]);
        match content {
            Some(c) => {
                feed(b"+");
                feed(c.as_bytes());
            }
            None => feed(b"-"),
        }
        feed(&[0]);
    }
    format!("{h:016x}")
}

/// A case's input tree in a temporary directory: `<tmp>/<root_name>/` with the
/// mutation applied (a written file's missing directories created), and
/// `<tmp>/inputs/` with the supplied generator inputs.
pub struct Materialized {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
}

pub fn materialize(
    repo: &RepoTree,
    changes: &BTreeMap<String, Option<String>>,
) -> Result<Materialized> {
    let tmp = tempfile::Builder::new().prefix("orion-tier2-").tempdir()?;
    let root = materialize_in(repo, changes, &tmp.path().canonicalize()?)?;
    Ok(Materialized { _tmp: tmp, root })
}

/// [`materialize`] into `base`, an existing empty directory the caller
/// owns; returns the case root, `<base>/<root_name>`.
pub fn materialize_in(
    repo: &RepoTree,
    changes: &BTreeMap<String, Option<String>>,
    base: &Path,
) -> Result<PathBuf> {
    let root = base.join(&repo.root_name);
    fetch::working_copy(&repo.pristine, &root)?;
    for (path, content) in changes {
        let p = root.join(path);
        match content {
            Some(c) => fs::create_dir_all(p.parent().expect("below the root"))
                .and_then(|()| fs::write(&p, c)),
            None => fs::remove_file(&p),
        }
        .with_context(|| format!("mutating {path}"))?;
    }
    if let Some(config) = &repo.repo_config {
        let p = root.join(REPO_CONFIG_ARG);
        fs::create_dir_all(p.parent().expect("has a parent"))?;
        fs::write(&p, config)?;
    }
    Ok(root)
}

/// Runs `engine` on a materialized case.
/// Runs `engine` on the tree at `root` with the repository's invocation,
/// `extra` appended to its arguments.
pub fn run_engine(
    engine: &dyn Engine,
    rc: &RepoCases,
    extra: &[String],
    root: &Path,
) -> EngineOutput {
    let arguments: Vec<String> = rc.arguments.iter().chain(extra).cloned().collect();
    let input = EngineInput {
        root,
        arguments: &arguments,
        env: &rc.env,
        languages: &rc.languages,
        module: None,
        reference: &rc.reference,
        reference_skew: None,
        orion_only: None,
        oracle: Oracle::Tree,
    };
    engine.run(&input)
}

/// Why `engine` declines the repository's cases, if it does.
pub fn skip_reason(engine: &dyn Engine, rc: &RepoCases) -> Option<String> {
    let input = EngineInput {
        root: Path::new("/nonexistent"),
        arguments: &rc.arguments,
        env: &rc.env,
        languages: &rc.languages,
        module: None,
        reference: &rc.reference,
        reference_skew: None,
        orion_only: None,
        oracle: Oracle::Tree,
    };
    engine.skip_reason(&input)
}

/// The expected BUILD files of a case: the checkout's, with the baseline patch
/// applied when there is one.
pub fn expected(repo: &RepoTree, parity_dir: &Path, expected: &str) -> Result<Files> {
    let mut files = repo.build_files.clone();
    if expected != CHECKED_IN {
        let path = parity_dir.join(expected);
        let p = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        patch::apply(&mut files, &p).with_context(|| format!("applying {expected}"))?;
    }
    Ok(files)
}

/// The gating differences between the expected and actual BUILD files and
/// exit codes.
pub fn compare(want: &Files, got: &Files, want_exit: i32, got_exit: i32) -> Vec<Mismatch> {
    let mut out = Vec::new();
    if want_exit != got_exit {
        out.push(Mismatch {
            shape: Shape::ExitCode,
            path: None,
            kind: None,
            attr: Some(format!("{want_exit}->{got_exit}")),
        });
    }
    let paths: BTreeSet<&String> = want.keys().chain(got.keys()).collect();
    for path in paths {
        let (w, g) = (want.get(path), got.get(path));
        if w == g {
            continue;
        }
        let text = |b: Option<&Vec<u8>>| b.map(|b| String::from_utf8_lossy(b).into_owned());
        if w.is_some() && g.is_none() {
            out.push(Mismatch {
                shape: Shape::FileMissing,
                path: Some(path.clone()),
                kind: None,
                attr: None,
            });
        }
        out.extend(diff_build(
            path,
            &text(w).unwrap_or_default(),
            &text(g).unwrap_or_default(),
        ));
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::StubEngine;

    fn info() -> KindInfo {
        KindInfo {
            mergeable: vec!["srcs".into()],
            resolve: vec!["deps".into()],
            ..KindInfo::default()
        }
    }

    fn repo_cases() -> RepoCases {
        RepoCases {
            id: "r".into(),
            commit: "0".repeat(40),
            reference: "gazelle-v2".into(),
            languages: vec!["go".into()],
            arguments: vec!["update".into()],
            env: BTreeMap::new(),
            repo_config: false,
            budget: 1,
            hand_written: vec![],
            eligible: BTreeMap::new(),
            cases: vec![],
        }
    }

    #[test]
    fn materializes_mutations_and_compares_build_files() {
        let tmp = tempfile::tempdir().unwrap();
        let pristine = tmp.path().join("src");
        fs::create_dir_all(pristine.join("a")).unwrap();
        fs::write(pristine.join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        fs::write(
            pristine.join("a/BUILD.bazel"),
            "go_library(\n    name = \"a\",\n    srcs = [\"a.go\"],\n)\n",
        )
        .unwrap();
        let kinds = BTreeMap::from([("go_library".to_string(), info())]);
        let tree = RepoTree::load(
            pristine.clone(),
            "https://github.com/o/name.git",
            kinds,
            BTreeSet::new(),
            true,
        )
        .unwrap();
        assert_eq!(tree.root_name, "name");
        assert_eq!(tree.repo_config.as_deref(), Some(""));

        let changes = tree
            .mutate(Mutation::RemoveBuildFile, Some("a/BUILD.bazel"))
            .unwrap();
        assert_eq!(digest(&changes), digest(&changes.clone()));
        assert_ne!(digest(&changes), digest(&BTreeMap::new()));
        let m = materialize(&tree, &changes).unwrap();
        assert!(!m.root.join("a/BUILD.bazel").exists());
        assert!(m.root.join(REPO_CONFIG_ARG).is_file());
        assert!(pristine.join("a/BUILD.bazel").exists());

        let out = run_engine(&StubEngine, &repo_cases(), &[], &m.root);
        let got = tree::build_files(&m.root).unwrap();
        let mismatches = compare(&tree.build_files, &got, 0, out.exit_code);
        assert_eq!(mismatches[0].shape, Shape::FileMissing);
        assert!(compare(&tree.build_files, &tree.build_files, 0, 0).is_empty());
        assert_eq!(
            compare(&tree.build_files, &tree.build_files, 1, 0)[0].shape,
            Shape::ExitCode
        );

        assert!(
            tree.mutate(Mutation::BlankAttributes, Some("MODULE.bazel"))
                .is_err()
        );
        assert!(tree.mutate(Mutation::Noop, Some("a/BUILD.bazel")).is_err());
    }

    #[test]
    fn a_fuzz_case_applies_its_recorded_input() {
        let tmp = tempfile::tempdir().unwrap();
        let pristine = tmp.path().join("src");
        fs::create_dir_all(pristine.join("a")).unwrap();
        fs::write(pristine.join("a/a.go"), "package a\n").unwrap();
        fs::write(pristine.join("a/gone.go"), "package a\n").unwrap();
        let tree = RepoTree::load(
            pristine,
            "https://github.com/o/name",
            BTreeMap::new(),
            BTreeSet::new(),
            false,
        )
        .unwrap();
        let from = Files::from([
            ("a/a.go".to_string(), b"package a\n".to_vec()),
            ("a/gone.go".to_string(), b"package a\n".to_vec()),
        ]);
        let to = Files::from([
            (
                "a/a.go".to_string(),
                b"package a\n\nimport \"x\"\n".to_vec(),
            ),
            ("naïve/b.go".to_string(), b"package b\n".to_vec()),
        ]);
        let input = patch::diff(&from, &to);
        let parity = tmp.path().join("parity");
        let rel = fuzz_input_path("r", "s1-2");
        fs::create_dir_all(parity.join(&rel).parent().unwrap()).unwrap();
        fs::write(parity.join(&rel), &input).unwrap();
        let cr = CaseRecipe {
            id: "r/fuzz/s1-2".into(),
            mutation: Mutation::Fuzz,
            path: Some("s1-2".into()),
            input: String::new(),
            extra_arguments: vec![],
            expected: None,
            exit_code: 0,
            signature: None,
            origin: None,
            accepted: None,
            reference_skew: None,
            note: None,
            stderr_diagnostics: None,
            stderr_unread: Vec::new(),
            stderr_skew: None,
        };
        let changes = tree.recipe_changes(&parity, "r", &cr).unwrap();
        assert_eq!(
            changes,
            BTreeMap::from([
                (
                    "a/a.go".to_string(),
                    Some("package a\n\nimport \"x\"\n".to_string())
                ),
                ("a/gone.go".to_string(), None),
                ("naïve/b.go".to_string(), Some("package b\n".to_string())),
            ])
        );
        assert_eq!(changes, tree.apply_input(&input).unwrap());
        assert!(tree.mutate(Mutation::Fuzz, Some("s1-2")).is_err());
        let m = materialize(&tree, &changes).unwrap();
        assert!(m.root.join("naïve/b.go").is_file());
        assert!(!m.root.join("a/gone.go").exists());
    }
}
