//! The Orion parity harness: runs BUILD file generation cases through an
//! [`Engine`](engine::Engine) and scores the output against the reference
//! generators' own expected output. The plan is `docs/orion/plan.md`, section
//! "Parity harness".
//!
//! Everything runs in-process: no subprocess, no Bazel. Each case gets a private
//! temporary copy of its input tree, and cases run in parallel.
//!
//! # Files
//!
//! All under `orion/parity/`:
//!
//! - `import/sources.json`, `import/import.py`: the pinned upstream test suites and
//!   the importer that converts them into `fixtures/` and the tier-1 part of
//!   `corpus.json`. Re-run it with `python3 -I orion/parity/import/import.py`.
//! - `fixtures/<suite>/<case>/`: tier-1 fixtures; `fixtures/NOTICE` records where
//!   each imported suite came from. The importer owns the suites `sources.json`
//!   lists and rewrites only those, keeping the hand-written files
//!   `import/rewrites.json` lists: the extensions of aspect-gazelle's orion and
//!   runner cases, rewritten to Orion's AXL API.
//! - `fixtures/orion-regressions/<case>/`: hand-authored minimised regression
//!   cases, with their own `corpus.json` entries. Their expected output is never
//!   written by hand: `orion-parity settle --case <id>` runs the pinned reference
//!   on the inputs and writes it ([`settle`]). The exception is a case of a
//!   documented difference from the reference, recorded as a `reference_skew`:
//!   its expected output is Orion's.
//! - `fixtures/orion-only/<case>/`: hand-authored cases of features only Orion
//!   has, such as `glob()` attribute values, each with an `orion_only` entry
//!   in `corpus.json` saying which; their expected output is Orion's, checked
//!   by hand, as no reference can settle it.
//! - `corpus.json`: every case ([`corpus`]).
//! - `repos.json`: the tier-2 repository manifest ([`repos`]), when present.
//! - `tier2/` and `baselines/`: the tier-2 kinds table, invocations, case recipes,
//!   scoreboard and baseline patches ([`tier2`]).
//! - `tier3/`: the input patches of recorded fuzz findings, whose recipes are
//!   tier-2 cases of the mutation `fuzz` ([`tier3`]).
//! - `scoreboard.json`: pass or fail per case ([`scoreboard`]).
//! - `schema/`: JSON schemas of `corpus.json` and `repos.json`.
//! - `stderr.json`: the diagnostic classes, Orion's code of each and the
//!   reference generators' recognisers ([`stderr`]).
//!
//! # Fixture format
//!
//! A fixture directory is Gazelle's `gazelle_generation_test` layout, with one
//! naming rule for every suite ([`fixture`]):
//!
//! - `<path>.in` is the input file `<path>`, and `<path>.out` the file `<path>` as
//!   it must be after the run. Gazelle's own suites map `BUILD.in` to
//!   `BUILD.bazel`, so their fixtures name it `BUILD.bazel.in`; rules_python and
//!   bazel-skylib map `BUILD.in` to `BUILD`, so theirs keep `BUILD.in`.
//! - A file named `.test-<name>` is the file `.<name>`, so a `.gitignore` under test
//!   does not apply to this repository.
//! - Every other file is an input that must be unchanged after the run.
//! - `arguments.txt` (one argument per line), `expectedStdout.txt`,
//!   `expectedStderr.txt` and `expectedExitCode.txt` (default 0) configure the run
//!   and are not part of the tree.
//! - A `MODULE.aspect` at the case root is configuration too: the
//!   `use_generate_language` declarations of the extensions a case of
//!   aspect-gazelle's orion or runner suites carries, which run as the case's
//!   `orion` language, in the order its `generate_language_order` gives when
//!   it calls it, else in declaration order.
//! - A `gitTracked.txt` at the case root is configuration too: the case's copy
//!   becomes a git work tree whose index holds every file `.gitignore` files do
//!   not match and the ignored files it lists, one per line, for cases of
//!   `.gitignore` applying only to untracked files.
//!
//! # Corpus
//!
//! `corpus.json` is `{"version": 1, "cases": [...]}`; each case has:
//!
//! | field | meaning |
//! | --- | --- |
//! | `id` | `<suite>/<case path>`, unique |
//! | `tier` | 1 (fixtures), 2 (repositories) or 3 (fuzzing) |
//! | `source` | `{"fixture": "<path under orion/parity>"}` or `{"repo": "<https URL>", "commit": "<sha>"}` |
//! | `languages` | Orion languages the case runs with |
//! | `reference` | the reference that settled the expected output: `gazelle-v2`, `gazelle-v1` or `aspect-gazelle` |
//! | `oracle` | `tree` (default) or `generated_rules`; see below |
//! | `arguments` | Gazelle-style arguments; for a fixture, equal to its `arguments.txt` |
//! | `env` | environment the reference ran with, paths relative to the case root (optional) |
//! | `tags` | free-form labels; Gazelle's `tests/` cases carry `v1` and/or `v2`, the cores the reference runs them on |
//! | `holdout` | held-out cases report only pass or fail to fixing agents |
//! | `check_stdio` | `false` when the reference does not check stdout and stderr (default `true`) |
//! | `stderr_skew` | `{"reason", "classes"}`: the diagnostic classes in which the case's messages may differ from the reference's by cause, and why ([`stderr`]); for an imported case, from its source in `import/sources.json` |
//! | `reference_skew` | why the pinned reference binary does not reproduce the expected output (optional; the case is also tagged `reference-skew`, and the reference engine skips it): a string when an imported suite's generator differs from the reference, or for a deliberate difference the plan documents, `{"reason", "reference", "upstream", "matching"}`: what Orion does and why, what the reference does and why that is wrong, the aspect-gazelle issue or pull request URL or exactly `none filed yet`, alone or followed by the repository of a difference in another reference in parentheses (`none filed yet (bazel-gazelle)`), and the ids of the cases of the nearest inputs where Orion still matches the reference, at least one, each a tier-1 case that is not retired and has no `reference_skew`; every `orion-regressions` skew is the latter, and `run` fails unless the plan's known differences name each such case and its matching cases |
//! | `orion_only` | what feature beyond the references the case tests, for a case of the hand-authored `orion-only` suite, which every case of that suite has and no other case does (optional): no reference has the feature, so the expected output is Orion's own, checked by hand against the plan; the reference engine skips the case, `settle` refuses it, and `reference` names the core behaviour Orion runs it with |
//! | `settled` | why the expected output is the pinned reference's, which `settle` wrote, rather than the imported suite's (optional) |
//! | `retired` | why the case no longer runs: it tests only a behaviour Orion deliberately does not have, such as a detail of aspect-gazelle's Starlark orion API that Orion's AXL API drops, a non-goal or a documented difference (optional); `run` leaves it out |
//!
//! The `tree` oracle compares the files on disk after a full run, as
//! `gazelle_generation_test` does. The `generated_rules` oracle is Gazelle's
//! `TestGenerateRules` for `language/go` and `language/proto`: each directory's
//! generated rules rendered alone into an empty file, loads fixed, compared with
//! the `BUILD.want` in that directory.
//!
//! # Tier-2 manifest
//!
//! `repos.json` lists the open-source repositories whose CI enforces their
//! generator, each pinned where that check passed:
//!
//! ```json
//! {"repos": [{
//!   "id": "example",
//!   "url": "https://github.com/org/example",
//!   "commit": "<40-character sha>",
//!   "languages": ["go", "proto"],
//!   "generator": {"reference": "gazelle-v2", "version": "0.47.0", "command": "bazel run //:gazelle -- -mode=diff"},
//!   "evidence": {"workflow": "ci.yaml", "job": "gazelle", "run_url": "https://github.com/...", "check_conclusion": "success"},
//!   "size": {"build_files": 120, "source_files": 900},
//!   "tags": ["go"],
//!   "holdout": false
//! }]}
//! ```
//!
//! `evidence` comes from the GitHub checks API, and `check_conclusion` must be
//! `success`. The harness validates the manifest on every run; [`tier2`] fetches
//! the repositories, builds their cases, settles them and runs them
//! (`orion-parity tier2 ...`).
//!
//! # Gates, scoreboard and ratchet
//!
//! BUILD file content and the exit code gate ([`compare`]), and so do the
//! messages by cause ([`stderr`]): the errors and warnings a run reports,
//! read from Orion's structured diagnostics and from the reference's stderr
//! through `stderr.json`'s recognisers, every reference line read or listed
//! as unclassified; stdout and stderr bytes are recorded
//! but do not. `run` writes one structured result per case to a results
//! file; `ratchet` fails when a case `scoreboard.json` records as passing did not
//! pass, or when the scoreboard and the run disagree on which cases exist;
//! `groups` ranks failures by signature ([`groups`]).

pub mod build_file;
pub mod compare;
pub mod corpus;
pub mod engine;
pub mod fixture;
pub mod groups;
pub mod orion;
pub mod reference;
pub mod repos;
pub mod runner;
pub mod scoreboard;
pub mod settle;
pub mod stderr;
pub mod tier2;
pub mod tier3;
pub mod watch;
