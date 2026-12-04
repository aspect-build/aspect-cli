# Native lint and format engine

`aspect format` can run formatters directly, as standalone binaries, instead
of through rules_lint's `format_multirun` targets. Results are cached per
file, so an unchanged file is never formatted twice. The engine defines
linters the same way, for `aspect lint`.

The Bazel path stays: `aspect format --formatter-target=...` keeps working,
alone or next to native formatters in the same run. With both, the target is
built first, the native formatters run, then the target runs, and the report
of modified files covers what either changed.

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

An alias of `format` (`format.alias(...)`) has formatters of its own, set the
same way under its name: `ctx.tasks["<alias>"].args.formatters = [...]`. An
alias whose `defaults` set `formatter_target` builds and runs that target
too.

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
  cached; so is a batch the tool could not start on (a missing executable or
  interpreter).
- `ok` (formatters only, optional) is a function
  `(exit_code, stdout, stderr) -> bool` for a tool whose exit code alone
  doesn't tell a finished run from one that did nothing: ktlint `--format`
  exits 1 both when unfixable errors remain (and prints them) and when its
  JVM fails to start (and prints nothing). The engine asks it about every
  batch whose exit code `exit_codes` lists; a batch it returns False for is
  a tool failure too, and is never cached.
- `parse` turns a run's output into findings: `engine.SARIF`, or a function
  `(stdout, stderr) -> list[dict]` returning findings in the shape
  `lib/sarif.axl`'s `sarif_diagnostics` produces.

### The per-file contract

A module promises that a file's result depends only on the file's content,
its path, the files matching `inputs`, and the tool. That is what lets the
engine cache by file, split a run's findings by file, and batch files any way
it likes. A formatter also promises that its output is formatted: run again on it,
the tool changes nothing. The engine checks that promise rather than trusting
it (see below), so a tool that breaks it is never cached for the files it
keeps changing. A tool with cross-file behaviour (`shellcheck -x` following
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
- A formatter's entry means "this content is already formatted". The engine
  records only content it saw the formatter leave byte-identical. After a
  formatter's batches finish, every file is hashed: a file the formatter left
  unchanged is recorded as it is. The files it rewrote get a second pass of
  the same formatter, batched the same way, and are hashed again: a file the
  second pass leaves unchanged is recorded with its new content, so a file
  the formatter just rewrote is a hit next time. A file the second pass
  changes again is left unrecorded and runs again next time: someone (an
  editor's autosave, an agent) edited it during the run, or the formatter is
  not idempotent. That way no machine records unformatted content as
  formatted, which matters once results are shared between machines. A
  warning names the files the second pass changed, so a formatter that never
  settles does not lose its caching unnoticed. The second pass costs one
  more run of the tool on the files it rewrote, and is skipped with
  `--result-cache=off`, which records nothing.

Only runs whose exit code `exit_codes` declares (and that `ok`, if given,
accepts) are recorded. Results live in an append-only log per tool key under
the CLI cache directory (`$ASPECT_CLI_CACHE`, else the platform cache
directory); a run appends one line, and the log is compacted when it grows.
Compaction drops entries for paths no longer in the repository's file index
and keeps, per path, the 8 contents recorded last (a content the compacting
run looked up counts as just recorded): enough to switch between a few
branches or undo an edit without running a file again, while the log grows
with the repository rather than with its history. `aspect gc` removes logs unused
for its idle period.

## Which files run

`aspect format` runs the formatters on files git lists: tracked files, and
untracked files `.gitignore` doesn't ignore, except those `.gitattributes`
marks generated. Outside a git repository it fails instead. Of those files it
runs the positional files and the files under positional folders; without
positional paths, the changed files under the current directory
(`--scope=changed`, the default) or every file under it (`--scope=all`),
through `--include-pattern` and `--exclude-pattern`. A positional path that
gives no such file (an ignored or generated file, a path that doesn't exist
or is outside the repository) is not formatted, and one warning names such
paths (the first ten) and why. The report of modified files lists the
untracked files the formatters changed too, though the uploaded
`format.patch` (a `git diff`) holds only tracked files.
