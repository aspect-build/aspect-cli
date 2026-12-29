//! `tier2 generate`: the `aspect generate` task itself on each selected
//! repository at its pinned commit, run as a user runs it, held to the
//! repository's no-op expectation.
//!
//! The harness's engine hands Orion what it translates from the reference's
//! invocation; this check hands the CLI only what a user does once, in a copy
//! of the checkout:
//!
//! 1. a `MODULE.aspect` declaring the repository's languages, in the
//!    generator's order, as AXL module dependencies on the extensions under
//!    `orion/extensions/` (Gazelle v2 cases with `visibility` first, as its
//!    `gazelle_binary` always includes it);
//! 2. `aspect setup generate <target>`, which moves the Gazelle target's
//!    arguments to root directives, unless the rule is recorded in
//!    `invocations.json` because no BUILD file of the repository holds it.
//!    Setup must run through, unless `invocations.json` records a stop it
//!    makes on the target by design: then it must make that stop, write
//!    nothing, and run through once the stop's advice is followed, as a
//!    user would follow it ([`super::stop`]);
//! 3. `aspect generate --mode=diff` with the flags the migration leaves on
//!    the command line ([`orion_core::gazelle::migrate`]), such as `--fix`.
//!
//! The diff must be empty. When it is not, the root BUILD file gets the
//! `format_profile` of the buildtools commit the reference vendors and the run
//! goes again, which says whether the default profile's formatting was all
//! that differed. A repository whose no-op expectation is a baseline patch
//! (the pinned reference does not restore its checked-in files) is held to
//! that instead, first with the default profile, then pinned: a fix-mode run
//! must leave each BUILD file as the baseline has it, or as checked in, since
//! the reference binary is not the repository's own (it has more languages,
//! and another Gazelle version), with the root BUILD file's added
//! directives.
//!
//! The CLI runs with `ASPECT_CLI_CACHE` in the work directory, and each copy
//! is removed when its repository is done.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use bazel_starlark::{Buildtools, IntoProfile};

use super::invocation::{Invocations, Recorded};
use super::manifest::{CHECKED_IN, Manifest, RepoCases};
use super::mutate::Mutation;
use super::patch::{self, Files};
use super::stop;
use super::{Selection, fetch, tier2_dir, tree};
use crate::repos::{Repo, Repos};

/// What the check found on one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No diff with the default formatting profile.
    Empty,
    /// No diff once the root BUILD file pins this profile.
    EmptyPinned(String),
    /// A fix-mode run, with the root BUILD file pinning `profile` when
    /// given, leaves each BUILD file as the recorded baseline has it, or,
    /// for those of `as_checked_in`, as the repository has it: where the
    /// pinned reference's output differs from the repository's own
    /// generator's, the run may side with either.
    Baseline {
        profile: Option<String>,
        as_checked_in: Vec<String>,
    },
    /// These BUILD files differ.
    Differs(Vec<String>),
    Error(String),
}

impl Outcome {
    fn passed(&self) -> bool {
        !matches!(self, Outcome::Differs(_) | Outcome::Error(_))
    }

    fn describe(&self) -> String {
        match self {
            Outcome::Empty => "empty".into(),
            Outcome::EmptyPinned(p) => format!("empty with format_profile {p}"),
            Outcome::Baseline {
                profile,
                as_checked_in,
            } => {
                let mut text = "the recorded baseline".to_owned();
                if let Some(p) = profile {
                    text.push_str(&format!(" with format_profile {p}"));
                }
                if !as_checked_in.is_empty() {
                    text.push_str(&format!(
                        ", but for {} BUILD files left as checked in: {}",
                        as_checked_in.len(),
                        as_checked_in.join(", ")
                    ));
                }
                text
            }
            Outcome::Differs(files) => format!(
                "differs in {} BUILD files: {}",
                files.len(),
                files.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
            ),
            Outcome::Error(e) => format!("error: {e}"),
        }
    }
}

/// Runs the check with the CLI binary `cli` over the selected repositories,
/// in copies under `work`, writing each differing run's diff to `out` when
/// given. Exits 1 when a repository differs or fails.
pub fn command(
    parity_dir: &Path,
    repos: &Repos,
    sel: &Selection,
    cli: &Path,
    work: &Path,
    out: Option<&Path>,
) -> Result<ExitCode> {
    let dir = tier2_dir(parity_dir);
    let manifest = Manifest::load(&dir.join("cases.json"))?;
    let invocations = Invocations::load(&dir.join("invocations.json"))?;
    let cache = fetch::cache_root()?;
    let cli = cli
        .canonicalize()
        .with_context(|| format!("no CLI binary at {}", cli.display()))?;
    let extensions = parity_dir.join("../extensions").canonicalize()?;
    fs::create_dir_all(work)?;
    let work = work.canonicalize()?;
    if let Some(out) = out {
        fs::create_dir_all(out)?;
    }
    let mut failed = 0;
    for repo in sel.apply(&repos.repos)? {
        let start = Instant::now();
        let outcome = match manifest.repo(&repo.id) {
            None => Outcome::Error("no cases; run `tier2 cases` first".into()),
            Some(rc) => {
                let check = Check {
                    parity_dir,
                    cli: &cli,
                    extensions: &extensions,
                    work: &work,
                    out,
                };
                check
                    .repo(&cache, repo, rc, &invocations)
                    .unwrap_or_else(|e| Outcome::Error(format!("{e:#}")))
            }
        };
        let mut described = outcome.describe();
        if !outcome.passed() {
            failed += 1;
        } else if invocations
            .repos
            .get(&repo.id)
            .is_some_and(|r| r.setup_stop.is_some())
        {
            described.push_str(", after setup's recorded stop");
        }
        println!(
            "{:<40} {:>6.1}s  {described}",
            repo.id,
            start.elapsed().as_secs_f64(),
        );
    }
    let _ = fs::remove_dir_all(work.join("cache"));
    Ok(if failed > 0 {
        println!("{failed} repositories differ or failed");
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// The Orion extensions `rc` runs, in the generator's order: visibility first
/// for Gazelle v2, whose `gazelle_binary` always includes it.
fn languages(rc: &RepoCases) -> Vec<&str> {
    let mut langs: Vec<&str> = Vec::new();
    if rc.reference == "gazelle-v2" {
        langs.push("visibility");
    }
    for l in &rc.languages {
        if !langs.contains(&l.as_str()) {
            langs.push(l);
        }
    }
    langs
}

struct Check<'a> {
    parity_dir: &'a Path,
    cli: &'a Path,
    extensions: &'a Path,
    work: &'a Path,
    out: Option<&'a Path>,
}

impl Check<'_> {
    fn repo(
        &self,
        cache: &Path,
        repo: &Repo,
        rc: &RepoCases,
        invocations: &Invocations,
    ) -> Result<Outcome> {
        let pristine = fetch::repo_dir(cache, repo);
        fetch::verify(&pristine, &repo.commit).context("run `tier2 fetch` first")?;
        let rec = invocations
            .repos
            .get(&repo.id)
            .context("not in invocations.json")?;
        let noop = rc
            .cases
            .iter()
            .find(|c| c.mutation == Mutation::Noop)
            .context("no no-op case")?;
        let root_name = repo
            .url
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .rsplit('/')
            .next()
            .unwrap_or("repo");
        let base = self.work.join(&repo.id);
        if base.exists() {
            fetch::remove_tree(&base)?;
        }
        fs::create_dir_all(&base)?;
        let root = base.join(root_name);
        let result = (|| {
            fetch::working_copy(&pristine, &root)?;
            let languages = languages(rc);
            self.declare_languages(&root, &languages)?;
            let migration = match &rec.rule {
                Some(_) if rec.setup_stop.is_some() => {
                    bail!(
                        "invocations.json records a rule and a setup_stop, but setup does not run on a recorded rule"
                    )
                }
                Some(_) => orion_core::gazelle::Migration {
                    flags: if rc.arguments.first().map(String::as_str) == Some("fix") {
                        vec!["--fix".to_owned()]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
                None => self.set_up(&root, rec, &languages)?,
            };
            let expected = noop
                .expected
                .as_deref()
                .context("the no-op case is not settled")?;
            self.outcome(repo, rc, expected, &pristine, &root, &migration)
        })();
        fetch::remove_tree(&base)?;
        result
    }

    /// Runs `aspect setup generate` on `rec`'s target in the copy `root`,
    /// whose `MODULE.aspect` declares `languages`, and returns the migration
    /// it makes. Setup must run through, unless `rec` records a stop: then
    /// it must stop as [`stop::held_to`] says and leave the copy as it was,
    /// and once the stop's advice is followed
    /// ([`stop::SetupStop::follow_advice`]) it must run through.
    fn set_up(
        &self,
        root: &Path,
        rec: &Recorded,
        languages: &[&str],
    ) -> Result<orion_core::gazelle::Migration> {
        let setup = ["setup", "generate", rec.target.as_str()];
        let before = rec.setup_stop.map(|_| tree::stat(root)).transpose()?;
        let migration = orion_core::gazelle::migrate(root, &rec.target)?;
        let (code, stdout, stderr) = self.cli(root, &setup)?;
        let (Some(stopped), Some(before)) = (
            stop::held_to(rec.setup_stop, code, &format!("{stdout}{stderr}"))?,
            before,
        ) else {
            return Ok(migration);
        };
        let changed = tree::changed(&before, &tree::stat(root)?);
        if !changed.is_empty() {
            bail!(
                "aspect setup generate stopped as recorded, saying nothing was written, but changed {}",
                changed.join(", ")
            );
        }
        stopped.follow_advice(root, &rec.target, languages)?;
        let migration = orion_core::gazelle::migrate(root, &rec.target)?;
        let (code, stdout, stderr) = self.cli(root, &setup)?;
        if code != 0 {
            bail!(
                "aspect setup generate stopped after its recorded stop's advice was followed:\n{stdout}{stderr}"
            );
        }
        Ok(migration)
    }

    /// Writes the `MODULE.aspect` declaring `languages`.
    fn declare_languages(&self, root: &Path, languages: &[&str]) -> Result<()> {
        let path = root.join("MODULE.aspect");
        let mut text = fs::read_to_string(&path).unwrap_or_default();
        for &l in languages {
            let dir = self.extensions.join(l);
            if !dir.is_dir() {
                bail!(
                    "no extension for language {l} under {}",
                    self.extensions.display()
                );
            }
            text.push_str(&format!(
                "axl_local_dep(name = \"generate_{l}\", path = \"{}\", auto_use_generate_languages = True)\n",
                dir.display()
            ));
        }
        fs::write(&path, text)?;
        Ok(())
    }

    /// Runs the CLI in `root` with `args`: its exit code, stdout and stderr.
    fn cli(&self, root: &Path, args: &[&str]) -> Result<(i32, String, String)> {
        let out = Command::new(self.cli)
            .args(args)
            .current_dir(root)
            .env("ASPECT_CLI_CACHE", self.work.join("cache"))
            .env_remove("CLAUDECODE")
            .output()
            .with_context(|| format!("running {}", self.cli.display()))?;
        Ok((
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }

    /// `aspect generate --mode=diff` with `flags`: whether it found no diff,
    /// and the diff. Fails when the run fails.
    fn diff(&self, root: &Path, flags: &[String]) -> Result<(bool, String)> {
        let mut args = vec!["generate", "--mode=diff"];
        args.extend(flags.iter().map(String::as_str));
        let (code, stdout, stderr) = self.cli(root, &args)?;
        match code {
            0 => Ok((stdout.is_empty(), stdout)),
            1 if !stdout.is_empty() => Ok((false, stdout)),
            _ => bail!("aspect generate exited {code}:\n{stderr}"),
        }
    }

    /// The outcome on the set-up copy `root` of `pristine`, whose no-op
    /// expectation is `expected`; `migration` is what the setup wrote and
    /// left on the command line.
    fn outcome(
        &self,
        repo: &Repo,
        rc: &RepoCases,
        expected: &str,
        pristine: &Path,
        root: &Path,
        migration: &orion_core::gazelle::Migration,
    ) -> Result<Outcome> {
        let flags = &migration.flags;
        if self.diff(root, flags)?.0 {
            return Ok(Outcome::Empty);
        }
        let profile = match rc.reference.as_str() {
            "aspect-gazelle" => Buildtools::AtEaa4d125,
            _ => Buildtools::At2eb4fcc,
        }
        .into_profile();
        let root_build = orion_core::gazelle::root_build_file(root, &migration.directives)?;
        let root_build = root_build.as_str();
        let pin = [(
            orion_core::config::FORMAT_PROFILE.to_owned(),
            profile.name.clone(),
        )];
        // The profile setup formatted the root BUILD file with, read before
        // any run below rewrites it.
        let setup_profile = orion_core::config::pinned_profile(
            root,
            &[root_build.to_owned()],
            &bazel_starlark::profiles::default_profile(),
        )
        .map_err(anyhow::Error::msg)?;
        // The BUILD files as set up: `pristine`'s, or `patched` by the
        // baseline, with the setup's directives and, when `pinned`, the pin.
        let set_up = |patched: bool, pinned: bool| -> Result<Files> {
            let mut files = tree::build_files(pristine)?;
            if patched {
                let p = fs::read(self.parity_dir.join(expected))?;
                patch::apply(&mut files, &p).with_context(|| format!("applying {expected}"))?;
            }
            let text = String::from_utf8(files.get(root_build).cloned().unwrap_or_default())?;
            let (directives, _) = orion_core::gazelle::not_overridden_by_root(
                root,
                root_build,
                &text,
                &migration.directives,
                &setup_profile,
            )?;
            let mut text = orion_core::gazelle::with_directives(
                root_build,
                &text,
                &directives,
                &setup_profile,
            )?
            .unwrap_or(text);
            if pinned {
                text = orion_core::gazelle::with_directives(root_build, &text, &pin, &profile)?
                    .unwrap_or(text);
            }
            files.insert(root_build.to_owned(), text.into_bytes());
            Ok(files)
        };
        let reset = |files: &Files| -> Result<()> {
            for path in tree::build_files(root)?.keys() {
                if !files.contains_key(path) {
                    fs::remove_file(root.join(path))?;
                }
            }
            for (path, bytes) in files {
                fs::write(root.join(path), bytes)?;
            }
            Ok(())
        };
        if expected == CHECKED_IN {
            reset(&set_up(false, true)?)?;
            let (empty, diff) = self.diff(root, flags)?;
            if empty {
                return Ok(Outcome::EmptyPinned(profile.name.clone()));
            }
            self.keep(repo, &diff)?;
            let files: BTreeSet<String> = diff
                .lines()
                .filter_map(|l| l.strip_prefix("+++ "))
                .map(|l| l.split('\t').next().unwrap_or(l).to_owned())
                .collect();
            return Ok(Outcome::Differs(files.into_iter().collect()));
        }
        for pinned in [false, true] {
            let own = set_up(false, pinned)?;
            let reference = set_up(true, pinned)?;
            reset(&own)?;
            let mut args = vec!["generate"];
            args.extend(flags.iter().map(String::as_str));
            let (code, _, stderr) = self.cli(root, &args)?;
            if code != 0 {
                bail!("aspect generate exited {code}:\n{stderr}");
            }
            let got = tree::build_files(root)?;
            let paths: BTreeSet<&String> = reference
                .keys()
                .chain(own.keys())
                .chain(got.keys())
                .collect();
            let mut as_checked_in = Vec::new();
            let mut differing = Vec::new();
            for path in paths {
                let g = got.get(path);
                if g == reference.get(path) {
                    continue;
                }
                if g == own.get(path) {
                    as_checked_in.push(path.clone());
                } else {
                    differing.push(path.clone());
                }
            }
            if differing.is_empty() {
                return Ok(Outcome::Baseline {
                    profile: pinned.then(|| profile.name.clone()),
                    as_checked_in,
                });
            }
            if pinned {
                self.keep(
                    repo,
                    &String::from_utf8_lossy(&patch::diff(&reference, &got)),
                )?;
                return Ok(Outcome::Differs(differing));
            }
        }
        unreachable!("the pinned attempt returns")
    }

    /// Writes `diff` to `<out>/<repo>.diff` when there is an output directory.
    fn keep(&self, repo: &Repo, diff: &str) -> Result<()> {
        if let Some(out) = self.out {
            fs::write(out.join(format!("{}.diff", repo.id)), diff)?;
        }
        Ok(())
    }
}
