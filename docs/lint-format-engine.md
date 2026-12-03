# Native lint and format engine

`aspect lint` and `aspect format` can run linters and formatters directly, as
standalone binaries, instead of through rules_lint's Bazel aspects and
`format_multirun` targets. Results are cached per file, so an unchanged file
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

## Which files run, and when Bazel runs

`aspect format` hands each formatter the files its `srcs` match among the
files in scope: the positional files as given; else the changed files
(`--scope=changed`, the default) or every file under the current directory
(`--scope=all`), filtered by `--include-pattern` and `--exclude-pattern`.
The files are the ones git lists (tracked, or untracked and not ignored),
less generated files (`.gitattributes` `rules-lint-ignored`,
`linguist-generated` and the like), symlinks and submodules.

`aspect lint` hands each linter the changed files when its strategy filters
by the change set (`hold-the-line`, `hold-the-file`), since findings
elsewhere would be dropped anyway; under a strategy that keeps every finding
(`soft`, `hard`), or when the change set can't be computed, it gets every
file under the current directory. With per-file caching, the whole-tree runs
cost only the files that changed since the last run. Target patterns select
targets for the rules_lint aspects only.

With native modules configured, the Bazel paths run too only when asked for:
`aspect format` builds `--formatter-target` only when it is set on the
command line, in config.axl or by a task alias, and `aspect lint` runs aspects
only when `aspects` names some.

A linter that exits with a code its module doesn't declare, or with a
findings code and no findings, could not lint, and the run fails under every
strategy, unlike a rules_lint aspect's exit code, which `--strategy` decides
about.

Native findings go through the same strategies, rendering, annotations and
PR comment features as rules_lint's. Each linter that lints any file hands
its findings, unfiltered, to the `lint_report` hooks as a SARIF file named
`<linter>.sarif`, with no results when it found nothing, as rules_lint
reports a clean target. The file stays until the task ends. Linter names
must be unique.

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
  cached. So is a linter's `"findings"` code when `parse` finds none in the
  output: the tool stopped before it wrote a report (a wrapper that fails
  early, say), and recording its files as clean would hide their findings.
- `parse` turns a run's output into findings: `engine.SARIF`, or a function
  `(stdout, stderr) -> list[dict]` returning findings in the shape
  `lib/sarif.axl`'s `sarif_diagnostics` produces. A finding's `file` is a
  path relative to the git root (the tools' working directory), absolute,
  or a `file://` URI; SARIF locations are decoded as URIs.

### The per-file contract

A module promises that a file's result depends only on the file's content,
its path, the files matching `inputs`, and the tool. That is what lets the
engine cache by file, split a run's findings by file, and batch files any way
it likes. A tool with cross-file behaviour (`shellcheck -x` following
`source`, type checkers, import resolution) either turns it off in its
arguments or is not a per-file module.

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

- A linter's entry holds that file's findings, often none. A batch with a
  finding the engine can't place on one of its files (no location, or a
  path that names none of them) is reported and not recorded, so a warm run
  reports what a cold one does.
- A formatter's entry means "this content is already formatted". After a run
  the engine records the oid of each file's new content, so a file the
  formatter just rewrote is a hit next time.

Only runs whose exit code `exit_codes` declares, and that report findings
when it means findings, are recorded. Results live in an append-only log per
tool key under the CLI cache directory (`$ASPECT_CLI_CACHE`, else the
platform cache directory); a run appends one line, and the log is compacted
when it grows. `aspect gc` removes logs unused for its idle period.
