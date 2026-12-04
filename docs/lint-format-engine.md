# Native lint and format engine

`aspect lint` and `aspect format` can run linters and formatters directly, as
standalone binaries or as Bazel targets built for running, instead of through
rules_lint's Bazel aspects and `format_multirun` targets. Results are cached per file, so an unchanged file
is never linted or formatted twice.

The Bazel paths stay: `aspect lint --aspect=...` and
`aspect format --formatter-target=...` keep working, alone or next to native
tools in the same run.

## Configuration

A linter or formatter is an AXL value, built with the constructors in
`@aspect//engine.axl`. The CLI ships modules for common tools under
`@aspect//engine/`, and a repository can write its own. `config.axl` selects
which ones run:

```python
load("@aspect//engine/buildifier.axl", "buildifier")
load("@aspect//engine/ruff.axl", "ruff")
load("@aspect//engine/shellcheck.axl", "shellcheck")
load("@aspect//engine/shfmt.axl", "shfmt")

def config(ctx):
    ctx.tasks["lint"].args.linters = [ruff.linter, shellcheck.linter, buildifier.linter]
    ctx.tasks["format"].args.formatters = [ruff.formatter, shfmt.formatter, buildifier.formatter]
```

### Tools that are Bazel targets

Tools that need a runtime and a dependency tree (ESLint and Prettier from
`node_modules`, ktlint and PMD on a JVM, RuboCop with its gems) come from a
Bazel target the repository already has, through `engine.target(label)`. The
modules for them take the label:

```python
load("@aspect//engine/eslint.axl", "eslint")
load("@aspect//engine/ktlint.axl", "ktlint")
load("@aspect//engine/pmd.axl", "pmd")
load("@aspect//engine/prettier.axl", "prettier")
load("@aspect//engine/rubocop.axl", "rubocop")

def config(ctx):
    ctx.tasks["lint"].args.linters = [
        eslint.linter("//tools/lint:eslint"),
        ktlint.linter("//tools/lint:ktlint"),
        pmd.linter("//tools/lint:pmd", rulesets = ["tools/lint/pmd.xml"]),
        rubocop.linter("//tools/lint:rubocop"),
    ]
    ctx.tasks["format"].args.formatters = [prettier.formatter("//tools/format:prettier")]
```

Before any file runs, the targets of the modules that have files to work on
are built in one Bazel build, the way `bazel run` builds them, under the
task's bazelrc. Each batch then starts the target as `bazel run` would, with
the target's `args` first and the module's after, and with absolute file
paths, since a launcher may change directory. A finding whose path is
relative to another directory is matched to the one file of its batch it
ends with. A target that fails to build fails the run.

A target tool's identity in the result cache is the git object id of its
executable and of every file in its runfiles, with its `args` and
environment, so a change to the tool, its plugins or its runtime starts a
fresh set of results. Hashing its runfiles costs about a quarter of a second
per 5,000 files. Configuration the tool reads from the repository rather
than from its runfiles (`eslint.config.mjs`, `.editorconfig`, `.rubocop.yml`)
has to be among the module's `inputs`, which the built-in modules list.

## Which files run, and when Bazel runs

`aspect format` hands each formatter the files its `srcs` match among the
files in scope: the positional files as given; else the changed files
(`--scope=changed`, the default) or every file under the current directory
(`--scope=all`), filtered by `--include-pattern` and `--exclude-pattern`. The files are the ones git lists (tracked, or untracked
and not ignored), less generated files (`.gitattributes` `rules-lint-ignored`,
`linguist-generated` and the like), symlinks and submodules.

`aspect lint` hands each linter the changed files when its strategy filters
by the change set (`hold-the-line`, `hold-the-file`), since findings
elsewhere would be dropped anyway; under a strategy that keeps every finding
(`soft`, `hard`), or when the change set can't be computed, it gets every
file under the current directory. With per-file caching, the whole-tree runs
cost only the files that changed since the last run.

With native modules configured, the Bazel paths run too only when asked for:
`aspect format` builds `--formatter-target` only when it is set on the
command line, in config.axl or by a task alias, and `aspect lint` runs aspects
only when `aspects` names some.

A linter that exits with a code its module doesn't declare could not lint,
and the run fails under every strategy, unlike a rules_lint aspect's exit
code, which `--strategy` decides about.

## Writing a module

```python
load("@aspect//engine.axl", "engine")

_CONFIG = ["**/pyproject.toml", "**/ruff.toml", "**/.ruff.toml"]

ruff = namespace(
    linter = engine.linter(
        name = "ruff",
        tool = engine.binary("ruff"),
        srcs = ["**/*.py", "**/*.pyi"],
        inputs = _CONFIG,
        check = lambda files: ["check", "--force-exclude", "--no-cache", "--no-fix", "--output-format=sarif", "--"] + files,
        parse = engine.SARIF,
    ),
    formatter = engine.formatter(
        name = "ruff",
        tool = engine.binary("ruff"),
        srcs = ["**/*.py", "**/*.pyi"],
        inputs = _CONFIG,
        format = lambda files: ["format", "--force-exclude", "--no-cache", "--"] + files,
    ),
)
```

- `tool` is `engine.binary(name)`: a pinned download resolved through
  `@aspect//tools.axl` (the CLI's built-in pins, overridden by the
  repository's `.aspect/tools.lock.json`).
- `srcs` selects the files the tool gets, as globs over git-root-relative
  paths.
- `inputs` lists every other file the tool reads that can change its result:
  config files, mostly. Matched across the whole repository.
- `check` / `format` build the tool's arguments for a batch of files. They
  are pure: the engine owns processes, batching, parallelism and the cache.
- `exit_codes` maps the exit codes that mean the tool worked to `"clean"` or
  `"findings"`. Any other exit code is a tool failure, and its batch is never
  cached.
- `parse` turns a run's output into findings: `engine.SARIF`, or a function
  `(stdout, stderr) -> list[dict]` returning findings in the shape
  `lib/sarif.axl`'s `sarif_diagnostics` produces.

- `fix` (optional) is `engine.fix(...)`: how the tool fixes a file, for
  `aspect lint --fix`. See [Fixes](#fixes).

### The per-file contract

A module promises that a file's result depends only on the file's content,
its path, the files matching `inputs`, and the tool. That is what lets the
engine cache by file, split a run's findings by file, and batch files any way
it likes. A tool with cross-file behaviour (`shellcheck -x` following
`source`, import resolution) either turns it off in its arguments or is a
project-scoped linter.

### Project-scoped linters

A type checker's findings on one file depend on the files it imports, so it
can't be cached per file. `engine.linter(..., scope = engine.PROJECT)` runs
the tool once over every file its `srcs` match in the repository, whatever
the change set, and caches that run's findings as one result, keyed by every
one of those files (path and oid) and the tool key. Any change to a matched
file runs it again; an unchanged tree is a hit. Strategies apply as usual:
under `hold-the-line`, only findings on changed lines are kept, though the
tool saw the whole project.

All the files go to one process, and a command line has a length limit. A
project-scoped module whose `check` would pass more than the engine's
128,000-character budget fails instead of running, so a module for a large
repository should leave the file list out and let the tool find the
project's files, as `ty.axl` does.

`build` names Bazel targets built before any linter runs, such as code
generators whose outputs the tool reads (`bazel-bin` on a search path). The
outputs aren't tracked by git, so list the generators' sources in `inputs`.
A `build` target that fails to build fails the run.

`@aspect//engine/ty.axl` is the built-in project-scoped module:

```python
load("@aspect//engine/ty.axl", "ty")

def config(ctx):
    ctx.tasks["lint"].args.linters = [
        ty.linter(
            python = ".venv",
            extra_search_paths = ["bazel-bin"],
            build = ["//proto:py_proto"],
            inputs = ty.INPUTS + ["**/*.proto"],
        ),
    ]
```

ty is given no paths: it checks the project as its own configuration
(`[tool.ty.src]`, `ty.toml`) and `.gitignore` describe it, while every file
`srcs` matches keys the cached result. `python` is the environment ty
resolves third-party imports from, such as a
`.venv` that `uv sync` builds from `uv.lock` (ty finds a root `.venv` on its
own). `ty.INPUTS` covers `pyproject.toml`, `ty.toml`, `uv.lock`,
requirements files and `.python-version`.

## Fixes

A linter whose module has a `fix` makes auto-fix patches, which go through
the same steps as rules_lint's: each linter's strategy keeps or drops them,
`--fix` applies them, a CI host gets them as the `lint-patches.tar.gz`
artifact, and the `lint_patch` hooks (PR suggestion comments) see them.
Patches are made only when they're wanted: with `--fix`, or when a feature
has a `lint_patch` hook. The fixer runs on the files the linter linted
that have a finding with `has_fix`, and never writes the work tree: only
the apply step does.

A native finding is never fix-bearing in the lint task's results, so on a
PR it is annotated like any other, unless a posted suggestion comment
shows its fix: with `--findings-destination=auto`, a finding that a posted
suggestion is correlated with (same file, line, linter and rule) gets no
annotation of its own. A suggestion that isn't posted, such as one over
the comment cap, leaves its finding annotated.

```python
ruff = engine.linter(
    name = "ruff",
    ...,
    fix = engine.fix(
        args = lambda files: ["check", "--force-exclude", "--no-cache", "--fix-only", "--diff", "--"] + files,
        output = engine.DIFF,
        exit_codes = [0, 1],
    ),
)
```

- `args(files)` builds the tool's arguments to compute fixes without
  writing anything: a dry-run, diff or stdout mode. A tool with no such
  mode gets no fix.
- `output` says how the fixes come back. `engine.DIFF` (the default): a
  unified diff of the batch on stdout, in any header style; each file's
  section must apply to its content exactly. `engine.STDIN`: the tool gets
  one file at a time, `args([file])` with its content on stdin, and prints
  the fixed file on stdout (an empty stdout is no fix). A function
  `(stdout, stderr) -> {file: fixed content}` reads anything else, such as
  ESLint's JSON.
- `exit_codes` lists the exit codes that mean the tool ran. Any other fails
  the run, as a linter's does, and nothing of its batch is recorded.

The engine reads each file once before its fixer runs (a file it can't
read as UTF-8, or that is gone, gets no fix), hands a `STDIN` fixer a copy
of that content, and diffs each fixed file against it with git (three
lines of context, whatever the git config says), so every patch has
one shape whatever the tool prints: `--- a/<path>` and `+++ b/<path>`
relative to the git root, then the hunks. It writes one patch per hunk,
named `<path>.AspectRulesLint<linter>.<n>.patch`, the shape rules_lint's
patches have, so the strategy of the linter named there decides about each
hunk on its own: under `hold-the-line`, a fix lands only where the lines
it edits in the work tree (its context aside; for a pure insertion, the
lines either side of it) are lines a finding would be kept on. A linter
with a `fix` therefore needs a name without `.` or `/`, and a
project-scoped linter can't take one, since fixes are cached per file.

The built-in modules that fix:

| Module       | Fix                                                                  |
| ------------ | -------------------------------------------------------------------- |
| `ruff`       | `ruff check --fix-only --diff` (safe fixes)                          |
| `shellcheck` | `--format=diff`                                                      |
| `buildifier` | `-lint=fix` over stdin; a file that isn't formatted is formatted too |
| `eslint`     | `--fix-dry-run`, each file's `output` in the JSON                    |
| `rubocop`    | `--autocorrect` over stdin (`--stdin`, `--stderr`; safe corrections) |

ktlint's JSON report doesn't say which errors it can correct, so its linter
has no fix (`ktlint.formatter` makes its corrections); PMD and ty make none.

## The result cache

Each linter or formatter has a **tool key**: a hash of the engine version,
the module name and version, the tool's pinned digest, the host OS and
architecture, the argument template, and the git object ids of every file
matching `inputs`. A change to any of them starts a fresh set of results.

Under a tool key, a result is stored per `(path, oid)`, where `oid` is the git
object id of the file's current content (`lib/git_files.axl`). Clean tracked
files get their oid from the git index without being read, so keying a large
repository costs one `git ls-files` plus hashing only the modified and
untracked files.

- A linter's entry holds that file's findings, often none.
- A formatter's entry means "this content is already formatted". After a run
  the engine records the oid of each file's new content, so a file the
  formatter just rewrote is a hit next time.
- A fixer's entry, under a tool key of its own (distinct from the linter's
  check), holds the file's fix as a patch, or nothing when the tool had no
  fix to make. A warm `aspect lint --fix` runs no fixer. A fix from the
  remote cache is used only when it is a patch of its own file and no
  other: exactly its `--- a/<path>` and `+++ b/<path>` lines, then that
  file's hunks and nothing else. Anything else is a miss, and the fixer
  runs.

Only runs whose exit code `exit_codes` declares are recorded. Results live in
an append-only log per tool key under the CLI cache directory
(`$ASPECT_CLI_CACHE`, else the platform cache directory); a run appends one
line, and the log is compacted when it grows. `aspect gc` removes logs unused
for its idle period.

`--result-cache=off` runs every file and records nothing. `--result-cache=verify`
runs every file, records the fresh results, and fails the run where a
recorded result differs from the fresh one: a module whose result depends on
something its `inputs` don't declare, or a wrong cache entry. Run it now and
then in CI to keep the cache honest.

### The remote tier

With a Bazel remote cache (REAPI v2), results are shared between machines.
By default (`--remote-result-cache=auto`) the endpoint is the bazelrc's
`--remote_cache` (else `--remote_executor`), with its
`--remote_instance_name` and `--remote_header` / `--remote_cache_header`
metadata; a cache that needs `--credential_helper` is skipped, since only
headers are sent. `--remote-result-cache=<uri>` names one directly and
`--remote-result-cache=off` turns it off. Results are written unless the
bazelrc says `--noremote_upload_local_results`, so read-only CI or developer
machines just read.

Results are stored as action-cache entries under synthetic digests no Bazel
action can have, the result itself in the entry's stdout blob:

- **Per file**: one entry per `(tool key, path, oid)`. A run uploads the
  results it computed, up to 256 per module; past that it is a whole-tree
  run, which the commit manifest covers.
- **Per commit**: a manifest of every result under a tool key for a commit
  (not for fixes, which run on some files only).
  A run whose work tree is exactly HEAD's and that leaves every file a module
  matches with a result uploads HEAD's manifest. REAPI has no batch lookup,
  so a branch reads the manifest of the nearest of its first-parent commits
  that has one (up to 8 back, then the merge-base its change set was taken
  against) and gets every file it didn't change in one call.

A file missing locally is looked up in the manifest, then on its own (up to
256 files per module per run; past that, running the tool is cheaper than the
round trips), then the tool runs. Remote hits are added to the local log.

The remote cache never fails a run. The first error other than a miss turns it
off for the rest of the run with one warning, and a blob whose content doesn't
match its digest is a miss.
