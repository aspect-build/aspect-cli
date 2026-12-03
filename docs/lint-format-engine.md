# Native lint and format engine

`aspect format` can run formatters directly, as standalone binaries, instead
of through rules_lint's `format_multirun` targets. Results are cached per
file, so an unchanged file is never formatted twice. The engine defines
linters the same way, for `aspect lint`.

The Bazel path stays: `aspect format --formatter-target=...` keeps working,
alone or next to native formatters in the same run.

## Configuration

A linter or formatter is an AXL value, built with the constructors in
`@aspect//engine.axl`. The CLI ships modules for common tools under
`@aspect//engine/`, and a repository can write its own. `config.axl` selects
which ones run:

```python
load("@aspect//engine/buildifier.axl", "buildifier")
load("@aspect//engine/ruff.axl", "ruff")
load("@aspect//engine/shfmt.axl", "shfmt")

def config(ctx):
    ctx.tasks["format"].args.formatters = [ruff.formatter, shfmt.formatter, buildifier.formatter]
```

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
  paths. Files marked generated in `.gitattributes` (`linguist-generated`,
  `gitlab-generated`, `rules-lint-ignored`, `aspect-format-ignored`) are
  never given to a tool.
- `inputs` lists every other file the tool reads that can change its result:
  config files, mostly. Matched across the whole repository, generated files
  included.
- `check` / `format` build the tool's arguments for a batch of files. They
  are pure: the engine owns processes, batching, parallelism and the cache.
- `exit_codes` maps the exit codes that mean the tool worked to `"clean"` or
  `"findings"`. Any other exit code is a tool failure, and its batch is never
  cached.
- `parse` turns a run's output into findings: `engine.SARIF`, or a function
  `(stdout, stderr) -> list[dict]` returning findings in the shape
  `lib/sarif.axl`'s `sarif_diagnostics` produces.

### The per-file contract

A module promises that a file's result depends only on the file's content,
its path, the files matching `inputs`, and the tool. That is what lets the
engine cache by file, split a run's findings by file, and batch files any way
it likes. A formatter also promises that its output is formatted: run again
on it, the tool changes nothing. The engine records a rewritten file's new
content as formatted, so a tool that would keep changing it is skipped where
an uncached run would change it again. A tool with cross-file behaviour (`shellcheck -x` following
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

- A linter's entry holds that file's findings, often none.
- A formatter's entry means "this content is already formatted". After a run
  the engine records the oid of each file's new content, so a file the
  formatter just rewrote is a hit next time.

Only runs whose exit code `exit_codes` declares are recorded. Results live in
an append-only log per tool key under the CLI cache directory
(`$ASPECT_CLI_CACHE`, else the platform cache directory); a run appends one
line, and the log is compacted when it grows. `aspect gc` removes logs unused
for its idle period.
