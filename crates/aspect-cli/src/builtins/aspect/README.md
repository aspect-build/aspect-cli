# `aspect` built-in tasks

Aspect-CLI ships with six built-in tasks that drive Bazel for the most common CI workflows. Each task pairs a Bazel command with cross-cutting integration — GitHub status checks, Buildkite annotations, artifact upload, runner health checks — so the underlying Bazel invocation surfaces consistently across every supported CI host.

> Looking for *how* to add a task or extend an existing one? See [`DEVELOPMENT.md`](DEVELOPMENT.md).

Every command is a task you can program, except the built-in commands (`describe`, `feature`, `version`, `help`, and the unlisted `get` credential helper) and command groups, which are commands but not tasks. `aspect --help` lists the commands by the `category` each task declares; the builtin command groups get their descriptions and categories from the `task_group()` declarations in [`groups.axl`](groups.axl), which a repo's own declaration of the same group overrides. See [`docs/axl.md`](../../../../../docs/axl.md) §18.

## Quick reference

| Task            | Verb / target            | Primary command surface                                     | `task_update.kind`   |
|-----------------|--------------------------|-------------------------------------------------------------|----------------------|
| [build](#build) | `bazel build`            | `aspect build [-- //... -//experimental/...]`               | `bazel_results`      |
| [test](#test)   | `bazel test`             | `aspect test [-- //... -//experimental/...]`                | `bazel_results`      |
| [lint](#lint)   | `bazel build` + lint aspects | `aspect lint --aspect=//tools/lint:linters.bzl%shellcheck`  | `lint_results`       |
| [format](#format) | `bazel run` of a `format_multirun` | `aspect format [--scope=changed\|git\|all]`                  | `format_results`     |
| [gazelle](#gazelle) | `bazel run` of a `gazelle()` / `aspect_gazelle()` target | `aspect gazelle [--check]`                                   | `gazelle_results`    |
| [run](run.axl)  | `bazel build` + run the binary | `aspect run //pkg:bin [-- args]`                            | `bazel_results`      |
| [delivery](#delivery) | Multi-phase delivery flow | `aspect delivery //pkg/foo:release //pkg/bar:release`        | `delivery_results`   |

Every task:

- emits **`task_update`** events through its lifecycle — the *first* (the `🔧 Setup` phase mark from `setup_phase`) drives surface init (GitHub check run + BK annotation) and carries the `subject`; middle ones live-render BES progress; the *last* (`final=True`) concludes the surfaces. There is a single lifecycle hook; the first and last updates carry the start/complete intent,
- captures the gRPC sink's invocation UUID into `results["sink_invocation_id"]` immediately after `ctx.bazel.build(...)` returns so the **Aspect Workflows** link surfaces in the live annotation rather than only on completion,
- runs `bazel_trait.build_start` / `bazel_trait.build_event` / `bazel_trait.build_end` hooks so features (artifact upload, BK section markers) fire,
- wires the compact execution log through `bazel_exec_log` so `bazel_trait.exec_log_event` hooks see every action Bazel ran — see [Execution log hooks](DEVELOPMENT.md#execution-log-hooks),
- runs `hc_trait.health_check` hooks inside `setup_phase` so the runner-environment / health-check BK sections render before the build.

---

## build

[`build.axl`](build.axl) · `bazel build` over the user's target patterns.

```sh
aspect build                               # //... in the current package
aspect build //my/pkg/...
aspect build -- //... -//experimental/...   # exclusions need a `--` separator
aspect build --config=ci --keep_going //...          # Bazel flags typed directly
aspect build -c opt --jobs 8 //...                   # Bazel's own spellings work
```

Key flags:

| Flag                       | Default | Notes |
|----------------------------|---------|-------|
| `--bazel-flag`             | (none)  | Forwarded as-is. Repeatable. Rarely needed: type the Bazel flag directly. Reach for this when a Bazel flag collides with one of the task's own. |
| `--bazel-startup-flag`     | (none)  | The same, as a startup flag (server-restarting). Typing a startup flag before the task name does this for you. |
| `--bes-backend`            | (none)  | `--bes_backend=<value>`. Repeatable. |
| `--bes-header`             | (none)  | `--bes_header=<value>`. Repeatable. |
| `--cancel`                 | `false` | Cancels any running invocation first. |
| `--bazel-output-base`      | (none)  | Pin the Bazel server instance. |
| `--target-pattern-file`    | (none)  | Newline-separated target patterns (mirrors Bazel `--target_pattern_file`). Cannot be combined with command-line patterns. |

Produces:

- **GHSC / BK annotation** — `bazel_results` summary (Targets / Build Metrics / Invocation / Workflows Runner / Workspace Status / Build Metadata / Options parsed).
- **Artifact uploads** (when `ArtifactUpload` is enabled): profile, BEP, execlog.
- **Reproducer command** under failures — copy-pasteable `aspect build //failed:tgt` line.

---

## test

[`test.axl`](test.axl) · `bazel test` over the user's target patterns.

Same flag surface as [`build`](#build), plus:

- `--coverage` — collect code coverage (`--collect_code_coverage --combined_report=lcov`). The merged LCOV report lands at `$(bazel info output_path)/_coverage/_coverage_report.dat`.
- `--coverage-report=PATH` — copy the merged LCOV report to `PATH` after a `--coverage` run.
- `--coverage-tool=BIN` + `--coverage-tool-arg=ARG` (repeatable) — run an external tool against the merged LCOV report (e.g. `genhtml`, `codecov`). `{report}` (or `{lcov}`) in any arg is replaced with the absolute report path; absent any placeholder, the path is appended as the last positional arg. The tool runs regardless of the test exit code, and tool failures surface as warnings (so uploaders can publish partial coverage).

  ```sh
  # genhtml: report path as positional
  aspect test --coverage \
    --coverage-tool=genhtml --coverage-tool-arg=-o --coverage-tool-arg=coverage-html

  # codecov: report path behind a flag
  aspect test --coverage \
    --coverage-tool=codecov --coverage-tool-arg=-f --coverage-tool-arg={report}
  ```

The renderer adds:

- **Test summary** rows in the BK / GHSC body: passed / failed / flaky / cached / timed-out, with per-test logs linked from the artifacts row when uploads are enabled.
- **Reproducer command** unifying build failures + failed tests (one copy-paste reruns everything that broke).

`task_update.kind` is `bazel_results`; build and test share a renderer because the BES event shape is the same modulo the extra test-specific events.

---

## lint

[`lint.axl`](lint.axl) · `bazel build --aspects=…` + SARIF processing.

```sh
aspect lint --aspect=//tools/lint:linters.bzl%eslint
aspect lint --aspect=//:linters.bzl%shellcheck -- //... -//excluded/...
aspect lint --strategy=hold-the-line     # only fail on errors in changed files (default)
aspect lint --strategy=hard              # fail on any error
aspect lint --strategy=soft              # surface diagnostics, never fail
aspect lint --fix                        # apply rules_lint patches in-place
aspect lint --target-pattern-file=targets.txt  # patterns from a file, as `aspect build`
```

Required: at least one `--aspect=//path:linters.bzl%name`. Repeatable to run multiple linters in one invocation.

Strategies (`--strategy=`):

| Strategy        | Fails on                                                                              |
|-----------------|---------------------------------------------------------------------------------------|
| `hold-the-line` *(default)* | error-severity diagnostics anchored on **changed lines** only             |
| `hold-the-file` | error-severity diagnostics in any **touched file** (every finding on that file)       |
| `hard`          | any error or linter-process failure                                                   |
| `soft`          | nothing (diagnostics still rendered)                                                  |

Per-linter strategy — `--linter-strategy=<linter>=<strategy>` overrides `--strategy` for one linter; repeat it for more. Linter names are the rules_lint names listed under 🧹 Linters (`ruff` matches `AspectRulesLintRuff`), case-insensitively, and the override applies to that linter's findings, patches, suggestions, and process failures. A malformed entry, an unknown strategy name, or two entries naming one linter fails before the build, and a linter that produced no output this run is noted under 🧹 Linters. When change detection fails, a run whose `--strategy` or any override is `hold-the-line` or `hold-the-file` fails before the build; `hard` and `soft` don't need the changed files. The Strategy row shows the overrides that differ from `--strategy`, e.g. `hold-the-line (ruff: hard)`.

```python
def config(ctx: ConfigContext):
    ctx.tasks["lint"].args.linter_strategies = ["ruff=hard"]
```

File-level findings — a SARIF result with a file but no `region` is file-level; a result with no location has no file. Both keep the files named by their `relatedLocations`, and scoped strategies keep them when their file or a related file changed. rules_lint's errorformat-based linters emit no `relatedLocations`, so for them only the finding's own file counts. They count toward totals and the exit code, list in the status body, and never post as review comments. When `--findings-destination` annotates (any mode but `comments`), a file-level finding annotates line 1 of its file.

Diagnostic destination — `--findings-destination` (in `config.axl`, `ctx.tasks["lint"].args.findings_destination`):

- `auto` *(default)* — split by surface affordance: on a PR, fix-bearing findings post as PR review comments (suggestion block renders inline) and non-fix findings post as check-run annotations; off a PR, every finding posts as an annotation (no comments surface available).
- `comments` — every finding posts as a PR review comment. Requires a PR.
- `annotations` — every finding posts as a check-run annotation. Suggestion blocks are dropped (the check-runs API has no patch primitive).
- `both` — every finding posts to BOTH surfaces. Reviewers see them inline in Files Changed *and* in the Conversation thread. Use when annotation visibility is the dominant constraint (some review workflows hide annotations).

Renderer: `lint_results`. Body has by-severity counts, by-tool counts, per-severity tables, plus the shared bazel detail body (Targets / Build Metrics / etc.) at the bottom.

---

## format

[`format.axl`](format.axl) · build a formatter target, run it on the changed files (or every file git knows about), diff before-and-after.

```sh
aspect format                                                        # changed scope (default)
aspect format --scope=git                                            # every file git tracks or doesn't ignore
aspect format --scope=all                                            # formatter walks the tree itself
aspect format --formatter-target=@buildifier_prebuilt//buildifier    # buildifier-only
aspect format --include-pattern='**/*.bzl'                           # only bzl files
aspect format --exclude-pattern='vendor/**'                          # skip vendor
aspect format --severity=warn                                        # warn but don't fail CI
aspect format --upload-format-diff                                   # upload `format.patch`
```

Verdict comes from a `git diff` between the pre-format and post-format working tree (after applying `--include-pattern` and `--exclude-pattern`). Under `--scope=git` an untracked file the formatter rewrote counts too, found by comparing git object ids; it has no hunks in `format.patch`. Non-empty diff + `--severity=fail` → exit 1; `--severity=warn` → exit 0 with status=warning; `--severity=info` → exit 0 with status=passed. The formatter binary's own non-zero exit fails the task regardless of `--severity`.

`--scope=changed` fails, before building the formatter, when the changed files can't be determined, for example in a shallow clone without the base commit: pass `--merge-base=<sha>` (or fetch the one you passed), make `--base-ref` available locally, or choose `--scope=git` or `--scope=all`. `--scope=git` fails outside a git work tree, also before the build, and a run with nothing to format never builds. The check run and annotation give the reason.

Renderer: `format_results`. The check-run / annotation summary shows the formatter-target label in the title (e.g. `Format //tools/format · 3 files need formatting`); the body lists affected files with a `aspect format` repro command and (when `--upload-format-diff`) a download link to the captured patch.

---

## gazelle

[`gazelle.axl`](gazelle.axl) · build a `gazelle()` / `aspect_gazelle()` target, run it once with `-mode=diff` to capture the patch, optionally apply it via `git apply -p0`.

```sh
aspect gazelle                                       # apply changes via git apply
aspect gazelle --check                               # CI mode: report only, don't apply
aspect gazelle --check tools/go services/api         # limit to specific subtrees
aspect gazelle --gazelle-flag=-progress              # forward flags to gazelle
aspect gazelle --gazelle-command=fix                 # use 'fix' subcommand
aspect gazelle --gazelle-target=//tools/gazelle:gazelle_from_source --config=pure_go
```

Why a single `-mode=diff` invocation rather than a check-then-fix sibling target: `with_check = True` only exists on `aspect_gazelle()` from `aspect_gazelle_prebuilt`; upstream `gazelle()` from rules_go has no equivalent. `-mode=diff` works on both.

Renderer: `gazelle_results`. Renders the gazelle target in the title (so `gazelle` and `gazelle_from_source` regression tasks render distinct titles), lists out-of-date BUILD files, and provides a `aspect gazelle` repro command.

---

## delivery

[`delivery.axl`](delivery.axl) · multi-phase delivery flow against a pluggable state backend.

```sh
aspect delivery //pkg/foo:release //pkg/bar:release
aspect delivery --mode=selective                # default: change-detect via state
aspect delivery --mode=always                   # always deliver (skip change detection)
aspect delivery --dry-run                       # preview without delivering
aspect delivery --dry-run=build                 # preview, but build the pending targets too
aspect delivery --force-target=//pkg/foo:release  # force one target through
```

Phase 1 builds the user's targets with the `hashsum_aspect` to compute action digests. Phase 2 queries the remote cache for those digests via `--experimental_remote_require_cached`. Phase 3 builds the pending targets and invokes their delivery entrypoints. Outcome buckets: `ok` / `skip` (already delivered) / `warn` / `fail` / `pending`.

`--dry-run` is tri-state (`false` / `true` / `build`). A preview skips phase 3: it exists to put the pending targets' runfiles on disk for a dispatch that a dry-run never performs, so a preview neither stamps nor materializes release artifacts. `--dry-run=build` opts that build back in for previews that need the manifest's per-target on-disk paths or the `not runnable` check.

Renderer: `delivery_results`. The body shows counts-by-outcome, per-outcome tables (label / hash / context), failed deliveries open by default, plus the shared bazel detail body from phase 1.

State backend: the task gets its "already delivered" store from the `DeliveryState.connect` hook ([`delivery_state.axl`](delivery_state.axl)). Unset, it is the Workflows daemon on `ASPECT_WORKFLOWS_DELIVERY_API_ENDPOINT` ([`private/lib/deliveryd.axl`](private/lib/deliveryd.axl)) on a runner that sets it, and Aspect's delivery API ([`private/lib/delivery_api.axl`](private/lib/delivery_api.axl)) with the Aspect Cloud credential elsewhere; `deliveryd.connect` or `delivery_api.connect` picks one everywhere. [`private/lib/redis_state.axl`](private/lib/redis_state.axl), deprecated, talks to Redis directly with deliveryd API v1's signature keys, on the generic client in [`redis.axl`](redis.axl) (URL parsing, TLS, AUTH, pipelining, one-shot reconnect; RESP2 codec in [`private/lib/resp.axl`](private/lib/resp.axl)), configured by `ASPECT_WORKFLOWS_DELIVERY_REDIS_ENDPOINT`, `_REDIS_CA_FILE`, `_REDIS_AUTH` and `_REDIS_LEGACY_TTL_SECONDS` (lifetime of the legacy `delivery-signature` keys it writes; default 7 days, `0` sets no TTL). Selecting it explicitly:

```python
load("@aspect//delivery_state.axl", "DeliveryState", "redis_state")

def config(ctx: ConfigContext):
    ctx.traits[DeliveryState].connect = redis_state.connect
```

### Custom delivery scheduling

By default delivery starts each target as soon as its release build output is
ready, in FIFO order, up to `--max-parallelization` at a time. Set
`DeliveryTrait.create_scheduler` to choose the order yourself, e.g. to deliver
a database migration before the services that depend on it.

The factory is called as `create_scheduler(ctx, plan)` once before the release
build. It is not called under `--dry-run` or when nothing is selected for
delivery. `plan` is a `DeliveryPlan`:

- `candidates`: every resolved target, before change detection.
- `selected`: the targets this run will deliver, including forced ones.
- `release_rc`: the `bazel.Bazelrc` of the release build (read-only).
- `report_progress(message)`: show progress on the status surface while the
  factory does slow work such as a `bazel query`. Throttled; safe to call often.

The factory returns a selector `choose_next(ready, outcomes)`. `ready` lists the
built targets that have not started, and `outcomes` maps finished targets to
`ok`, `skip`, `warn` or `fail`. Return one label from `ready` to start it, or
`None` to wait. Every label is normalized: written as in this workspace, with
the target name spelled out (`//svc:svc`). Pass the labels of your own graph
through `normalize_label` from `@aspect//bazel.axl` before comparing them. A
`skip` means this digest was already delivered;
`ok` is reported only after delivery state has been saved.

```python
load("@aspect//bazel.axl", "normalize_label")

def _create_scheduler(ctx, plan):
    prerequisites = {}  # label -> labels that must be delivered first
    for label in plan.selected:
        plan.report_progress("Querying prerequisites of " + label)
        deps = ctx.bazel.query("deps({}) intersect set({})".format(label, " ".join(plan.candidates)))
        names = [normalize_label(t.name) for t in deps]
        prerequisites[label] = [name for name in names if name != label]

    def choose_next(ready, outcomes):
        for label in ready:
            if all([outcomes.get(dep) in ["ok", "skip"] for dep in prerequisites.get(label, [])]):
                return label
        return None

    return choose_next
```

Do all I/O in the factory: the selector runs inside the dispatch loop and must
not block. Delivery still owns spawning, logs, state, the manifest and
`--max-parallelization`, and independent targets still run in parallel.

Failures:

- The factory raises or returns something other than a callable: every
  selected target fails with `scheduler_planning_failed` and the release build
  does not run.
- The selector raises or returns a label that is not in `ready`: no further
  deliveries start, running ones finish, and the rest fail with
  `scheduler_error`.
- Targets the selector never picks fail with `scheduler_blocked` once all
  builds and deliveries have finished.

A runnable example that orders deliveries by `deliver_after=<label>` tags lives in
[`examples/delivery-scheduler`](../../../../../examples/delivery-scheduler).

Run `aspect dev test-delivery-scheduler` for the unit tests.

---

## worktree

[`worktree.axl`](worktree.axl) · a pool of checkouts, each leased to the agent session that works in it. `aspect worktree --help` lists its commands.

The `WorktreePool` feature sizes the pool: `--worktree-pool:max-slots` (default 8, advisory), `--worktree-pool:abandoned-grace-hours` (default 24, how long a stopped session's slot is kept for it) and `--worktree-pool:max-idle-days` (default 30, how long a free slot may go unused before the sweep in `add`, or `prune`, deletes it), or `ctx.features[WorktreePool].args.*` in `config.axl`. `add` refuses an idle limit below 1. `aspect worktree prune --worktree-pool:max-idle-days=7` prunes deeper once. `aspect feature worktree-pool` describes all three.

### A session under `claude remote-control`

The bridge of `claude remote-control` runs the `WorktreeCreate` hook before the session exists, so the lease names the bridge, and it reads as running for as long as the bridge lives. The session takes the lease over with a second hook. Both hooks name the same id, one the bridge can give each session and that does not change when the session resumes:

| Hook              | Runs                                        | From             |
|-------------------|---------------------------------------------|------------------|
| `WorktreeCreate`  | `aspect worktree add ... --agent-id <id>`   | The bridge       |
| `SessionStart`    | `aspect worktree inspect --agent-id <id>`   | Inside the slot  |

The session can then run `aspect worktree release` itself. Without the `SessionStart` hook, the slot stays held while the bridge runs, and each new session takes another slot.

---

## history

[`history.axl`](history.axl) · `aspect history list`, `aspect history show <id>` and `aspect history browse`: the tasks run on this machine, from the record each run keeps in the task history (`task.json`), read through `ctx.std.history`. Every task gets a record when it starts, a repo's own in `.aspect/` included, unless it is declared with `task(keep_history = False)`, as the `aspect history` tasks are. The history keeps one folder per Aspect workspace (the root `config.axl` and the tasks hang off, `std.env.aspect_root_dir()`: the closest `MODULE.aspect` or `.aspect/version.axl`, else the Bazel workspace), so a Bazel sub-workspace's runs go with the rest; the folder is named by the MD5 of the workspace root's resolved path. A run outside any workspace goes in the folder of the directory it ran in. Each folder's `workspace.json` names it: `root`, `created`, `"workspace": false` outside any workspace, and, for a workspace or directory in a git repository, `repo`, its common git directory, the same for a clone and its worktrees, and `origin`, its `remote.origin.url` with any user information left out (an ssh URL's bare user name kept). git runs only when these are missing, when the repository is gone or its `config` changed (so a git command that writes `config`, such as deleting a branch, setting an upstream, `git switch` to a remote branch or `git submodule sync`, has the next task ask git once), a day after git could not tell (`"repo": null` and `checked`), or when where the checkout's `.git` leads changed (`git_link`: a `.git` file's contents or a `.git` directory's resolved path, links followed), as when a worktree is pointed at another repository; no time on `.git` counts. A workspace no longer in a git checkout loses `repo`, `origin`, `checked` and `git_link`, without asking git. The record holds its command line, where it ran (directory, git branch and commit), how it ended, and each Bazel invocation with the counts and failures from its build event stream, each failure pointing at the logs `History` kept for it. Command lines are shown redacted: the header and env-passthrough rules of the build event stream, and any flag declared `args.string(secret = True)`. Each such run also keeps its whole output, its secret flag values redacted: `output.log` as plain text and `output.ansi` with its colour. A build without a console processor (a task's `ctx.bazel.build` without `output =`) writes to the terminal directly and is not kept, nor is what `bazel run`'s program writes. A run's output and its builds' files are its files, under the history's size budget. A task that runs Bazel many times (a `--watch` session) keeps only its newest 10 Bazel invocations, their files (`bazel/<n>/`) and their records, however long it runs: an older one leaves its run's record once its upload is over, then its files go, the record summing up those it dropped (`dropped`: how many, their numbers, how many failed, their counts), which `aspect history show` lists as one line before the rest (`Bazel 1-14 dropped (14 builds)`). A long session also prunes the rest of the history as it goes: every build starts a prune unless one ran within `Retention::every` (10 minutes), never touching its own entry. When the budget removes a run's files, its record stays, its command line redacted on disk; records alone are kept for 90 days, 5,000 at most in each workspace and 20,000 in all. `aspect gc` removes a workspace's folder once the workspace is gone and its newest run is 90 days old, as after a deleted worktree; one on a volume not mounted stays until it is back (the mount point its root was under is noted in `workspace.json`, `mount`). A folder is renamed aside before it goes and put back if a run came into it meanwhile. A run that kept no files keeps its command line as typed (readable by its user alone) until its record goes.

`list` lists the Aspect workspace you are in, another with `--workspace=<dir>` (a directory in it, however spelled, resolved as the CLI finds its own root), or every one with `--workspace=all` (or `*`, the runtime's own `ctx.std.history.ALL`; a directory named `all` is `./all`), each line then naming its workspace, and its Bazel sub-workspace where one applies (`proj/e2e`); one workspace's list with any run in a Bazel sub-workspace names each run's (`e2e`, `.` for the workspace's own root). By default it lists the runs that started Bazel, or, when `config.axl` names tasks (`ctx.features[History].args.default_tasks = ["build", "test", "deploy"]`, each as typed after `aspect`), the runs of those; `--all-tasks` lists every run, and `--kind` (a task as typed, or its kind) or `--builds` (runs that started Bazel) lists those instead. An empty list says why, and how many runs `--all-tasks` lists, and names a default task no run anywhere is a run of. It also filters by outcome (`ok`, `failed`, `error`, `cancelled`, `running`, `abandoned`) and git branch. `show` finds a run by its ID, or the start of one, in any workspace, and names the runs a start several IDs share. `list` and `show` print times in local time (their `--output=json`, as the record has them, in UTC) and nothing around what they show, and say when a newer aspect wrote a run they cannot read. Each record from `ctx.std.history` names its builds' kept event streams (`build_events`), which `bazel.build_events.read(path)` replays as the same `BuildEvent` values a live build yields, so code written for a build's events reads an earlier build's. `ctx.std.history.read_output(record)` reads a run's output back as it was shown (its `output.ansi`), each line as a live build's `output_feed()` gives it, None when the run kept no console, and fails when one was kept but cannot be opened or read (the History screen then opens the run with why in its Console), `census()` counts the runs kept (`census(since = record["dir"])` only those from the newest down to that run), and `builds_kept()` gives how many of a task's newest Bazel invocations it keeps (each build carries its `number`, which counts the dropped ones). `list` and `census` read the current run's workspace unless given a directory (`workspace = <dir>`, resolved to its workspace as the CLI finds its own) or `ctx.std.history.ALL` (`"*"`) for every one (the CLI's word `all` is refused unless it names a directory); `census` also gives the root it read (`workspace`); `list(kind = ...)` takes a task as typed or its kind, and `list(tasks = [...])` keeps the runs of those tasks; `default_filter(tasks = [...])` gives the `list` arguments for the default listing (`history_settings.default_filter(ctx)` passes the History feature's `default_tasks`); `get(id)` gives `{"ambiguous": True, "matches": [...]}` for a start several IDs share; and `workspaces(repo = None, dirs = None)` lists each workspace's `workspace.json` (only the folders `dirs` names, read alone, when given), with its folder, its newest run and when that started, the one used most recently first, `repo` naming any checkout of a repository or its common git directory. What a list shows is [`private/lib/history_query.axl`](private/lib/history_query.axl)'s, which `aspect history` and the History screen both lay out: `query` (the `list` arguments for a workspace, the default listing, `--kind`, `--builds`, `--all-tasks`, an outcome, a branch and a limit), `row` (a run's ID, task as typed, command line, outcome, conclusion and error, times, build and failure counts, results pages, branch, commit and dirtiness, its Aspect workspace and the Bazel workspace it ran in, repository, and when its files were pruned), `places` (the workspace column: each workspace's name in every workspace's list, `proj/e2e` for a Bazel sub-workspace; the sub-workspace, `e2e`, in one workspace's list with any run in one), `outcome` (as the runtime decides it: `ok`, `failed`, `error`, `cancelled`, `running`, `abandoned`), `empty` (what an empty list says, a default task no run anywhere is a run of, and how to list what the default hid, `--all-tasks` or a screen's keys), `resolve` (a run by its ID, the start of one or its folder, ambiguity included) and `workspaces` (each with its name, told apart from the others', and whether its root is gone, by the runtime's rule). `browse` is the `Dashboard`'s History screen on its own (`h` on the dashboard opens it too): the default listing's runs, in the current workspace, `f` and `w` widening it; Enter opens a run as the dashboard showed it, read back from those files. `aspect history`'s own runs are not kept, nor is anything of a task declared with `keep_history = False`: `ctx.std.history.entry()` is None, the failure summary names no `aspect history show`, and its builds' logs go to the temp dir. A build's raw console log there (`aspect-console-*`) stays when the build failed or its console hid lines, named the log itself or cut it short, named as a kept log is; otherwise, and for a build never waited for whose console needed nothing, it is removed when the task ends and named nowhere (`build.output_log_kept`). A task with its own `bazel.output.processor` and no failure summary has its console name the log, so it keeps the folder on every build. `aspect gc` removes your own a week old. A task ID (`--task:id`) is checked against the history only for a task that keeps one.

---

## Cross-cutting features

| Feature                  | File                                                                       | Activation                                              | What it does |
|--------------------------|----------------------------------------------------------------------------|---------------------------------------------------------|--------------|
| `Workflows`              | [feature/workflows.axl](feature/workflows.axl)                             | Opt-in via config; only fully active on Aspect Workflows runners | Wires BES forwarding, build metadata, runner health checks, `--color=yes` where Bazel misdetects color (not when `std.io.stderr.color` is off), CI-host quirks (GitHub runner-tracking suppression, Buildkite section markers). |
| `GithubStatusChecks`     | [feature/github_status_checks.axl](feature/github_status_checks.axl)       | `enabled = True` (default); skips silently outside CI / non-github.com host | Creates / updates a GitHub check run via the Aspect GitHub App token. |
| `GithubStatusComments`   | [feature/github_status_comments.axl](feature/github_status_comments.axl)   | `enabled = True` (default); GitHub Actions + PR only    | PR-level *aggregated* sticky comment that rolls every sibling task into one body. Polled and PATCHed in place. |
| `GithubLintComments`     | [feature/github_lint_comments.axl](feature/github_lint_comments.axl)       | `enabled = True` (default); PR only; what posts follows `aspect lint --findings-destination` | Posts SARIF findings as PR review comments (channel 2) and rules_lint patches as suggestion-block comments (channel 3). |
| `GitlabLintComments`     | [feature/gitlab_lint_comments.axl](feature/gitlab_lint_comments.axl)       | `enabled = True` (default); fires on `aspect lint` task updates when a GitLab MR context is detected (`CI_MERGE_REQUEST_IID` on GitLab CI, or the `ASPECT_GITLAB_*` overrides on Aspect Workflows runners on other hosts) | Posts `aspect lint` findings as inline GitLab MR diff discussions, with one-click suggestion blocks where a fix patch is available — the GitLab counterpart to `GithubLintComments`. Auth via the Aspect GitLab App token (`api` scope), same flow as `GitlabStatusComments`. |
| `BuildkiteAnnotations`   | [feature/buildkite_annotations.axl](feature/buildkite_annotations.axl)     | `enabled = True` (default); requires `BUILDKITE` env    | Posts `buildkite-agent annotate --scope=job` annotations with a leading task pill. |
| `ArtifactUpload`         | [feature/artifacts.axl](feature/artifacts.axl)                             | `args.upload_*` flags per-task                          | Uploads testlogs / build-failure logs / profile / BEP / execlog to the host CI; registers each URL via `artifacts.append`. |
| `Dashboard`              | [feature/dashboard.axl](feature/dashboard.axl)                             | `--dashboard` (off by default); a terminal only, never CI or a coding agent | `build`, `test`, `lint`, `gazelle` and `format` in a live dashboard from their start: the task's console, each build's running actions and results (folded to a row once it ends), tabs for failures (logs, attempts, a peek at the source), metrics and the invocation's details; on exit the console and a summary go to the scrollback. Its colours come from the theme. |
| `History`                | [feature/history.axl](feature/history.axl)                                 | `args.action_logs` / `args.test_logs` / `args.default_tasks` | Keeps builds' action logs and test logs (hard-linked), failed ones' by default, in the task history, with an index beside each (`actions.json`, `testlogs.json`). `default_tasks` names the tasks whose runs `aspect history list` and the History screen show by default (else the runs that started Bazel). |
| `WorktreePool`           | [feature/worktree_pool.axl](feature/worktree_pool.axl)                     | `args.max_slots` / `args.abandoned_grace_hours` / `args.max_idle_days` | Sizes the `aspect worktree` pool: the advisory slot limit, how long a stopped session's slot is kept before another `add` takes it back, and how long a free slot may go unused before `add` or `prune` deletes it. |
| `BuildEvents`            | [feature/build_events.axl](feature/build_events.axl)                       | Always on; `args.max_retries` / `retry_min_delay` / `retry_max_buffer_bytes` / `timeout` / `max_event_bytes` | Retries, replay buffer and upload deadline for every BES backend the CLI streams to, and the size every event of a build streamed to one is held to (a failed action's command line is cut to fit). |
| `Telemetry`              | [feature/telemetry.axl](feature/telemetry.axl)                             | `ctx.telemetry.exporters.add(...)` in config            | OTLP traces / logs / metrics export. |
| `Console`                | [feature/console.axl](feature/console.axl)                                 | `enabled = True` (default); every task, and every `ctx.bazel.build` / `ctx.bazel.test` that redirects neither stdout nor stderr | Lays out the lines Aspect prints around a task (`--console:template-preset`, `templates`, `task_presets`, `task_templates`), and processes Bazel's stderr: relative paths, collapsed similar warnings, recapped errors, folded runs of repeated lines, and tips for failures it recognizes (tip rules, `@aspect//bazel/console_tips.axl`), with a raw log of the console (Bazel's stderr, and its stdout when both go to one file) and a file per collapsed kind. `--console:bazel-view=agent` (auto-detected) shows Bazel's console as plain lines without progress; `--console:enabled=false` puts Aspect's lines back in the `full` layout and leaves stderr inherited unless another feature adds stages of its own. |
| `Tips`                   | [feature/tips.axl](feature/tips.axl)                                       | `enabled = True` (default)                              | Collects per-task tips and surfaces them on the terminal, check-runs, and PR comments. Disable or silence ids via `ctx.features[Tips]` in config. |

Every feature takes `--<name>:enabled[=true|false]` on every task (`ctx.features[X].enabled` in `config.axl` sets its default), and the bare `--<name>` is its short form: `aspect build //... --console=false` is `--console:enabled=false`, and `--notify` alone turns `Notify` on. Both override `config.axl`; giving both with different values is an error. A feature has no short form where the bare flag already belongs to something else: `Deployment`, whose `--deployment` picks the deployment; any feature on a task with an arg of the same name; and a feature named like a Bazel flag on the tasks that forward it to Bazel (a `Profile` feature leaves `aspect build --profile=p.json` to Bazel), or on every task for a Bazel startup option (`--quiet`). `aspect feature <name>` lists the short form beside `--<name>:enabled` and names the commands it is left to; `aspect describe 'feature <name>'` reports them as `shorthand_unavailable_on`.

`GithubStatusChecks` and `BuildkiteAnnotations` delegate per-kind rendering through [`lib/check_dispatch.axl`](lib/check_dispatch.axl) so adding a new task kind is a single dispatch-table entry rather than an N×2 update. `GithubStatusComments` aggregates *across* tasks (one PR comment per run); `GithubLintComments` posts at the diagnostic-anchor level inside the PR's Files Changed view.

### File links

On a terminal, `print()` and the CLI's own lines on stderr link the URLs they
name and the paths to files that exist, as Bazel's console is linked: a click
opens the file in your editor at the line. In Terminal.app, which shows no
such link, the URL is written beside the path. A coding agent, a CI job and
`TERM=dumb` get plain text. What a link opens, and where that is set, is the
`Console` feature's `file_hyperlink_format`.

What a task writes with `ctx.std.io.stdout.write` or
`ctx.std.io.stderr.write` is never linked, nor is what the CLI or Bazel
writes to stdout, in the scrollback `--dashboard` leaves too. A child's
output merged onto the terminal (as under `--dashboard`, where stdout and
stderr are one) is console output: plain when first written, and linked
in that scrollback like the rest of the console.

To switch file links off (URLs stay links), set `none` in one of these. The
first of these that is set wins, ahead of the repository's
`.aspect/config.json` and any `config.axl`:

- `--console:file-hyperlink-format=none` on the command line;
- `ASPECT_FILE_HYPERLINK_FORMAT=none` in your environment;
- `"editor": "none"` in `~/.aspect/config.json`.

To leave a path in a `print()` unlinked, wrap it in `unlinked` from
`@aspect//helpers.axl`. Use it for a long list of paths, where a link on
every row is noise (the built-in `Changed files:` listing does), or for a
path that is data rather than a place to open, such as a file name to type
in a hint. `print()` never links it, in the `--dashboard` scrollback too.
It adds invisible markers, which `print()` and `ctx.std.io.stdout` and
`stderr` drop; other sinks keep them (`ctx.std.fs.write`, a file or a
child's stdin, a tip's or a comment's body, JSON), so use it only for
terminal text.

```python
load("@aspect//helpers.axl", "unlinked")

def _impl(ctx: TaskContext) -> int:
    for path in ["src/a.cc", "src/b.cc"]:
        print("  " + unlinked(path))
    return 0
```

### Dashboard

`aspect build //... --dashboard` (also `test`, `lint`, `gazelle` and `format`)
takes the terminal's alternate screen for the task, from its start. It stays
off on CI, under a coding agent, with `TERM` dumb or unset, off a terminal,
and under 40x12, saying why on stderr.

What it shows:

- **Header:** the task and how long it has run, then at its right end, while
  a build runs, Bazel's own status (`16 actions, 15 running`), or, where the
  bar isn't drawn (panes folded, or a short screen), how far the build is
  (`3,830 of 8,563+ actions done`, `+` while Bazel analyses); between builds,
  the task's phase; once the task has ended, only what its ✔/✗ can't say
  (`interrupted`, `ended without a result`).
- **Build panes**, while a build runs (`p` folds and opens them; each ended
  build folds to a row; in Metrics or Details, `<`/`>` picks the build the
  bar, Results and those tabs show):
  - a bar of the build's progress, solid: Bazel's done count `█` in the
    theme's progress colour, the rest of its total `░` muted (the glyphs
    alone tell them apart without colour), its label `3,830 of 8,563+
    actions` while it runs and `8,590 actions` at its end (`53 of 60
    actions` where it stopped short);
  - the actions running now, yellow past a minute and red past five, then
    the slowest once the build has ended;
  - Results: targets (`192 analyzed`, as Bazel's `Analyzed N targets` counts
    them; Metrics adds every target configured for the build), tests (`7
    passed (5 cached)`, running and pending), and the actions: `N
    evaluated`, Bazel's own count of the actions it evaluated (`N of T
    evaluated` while it is short of Bazel's total: live, or where the build
    stopped early), then what Bazel measured, `R ran · H cache hits (P%)` (P
    the cache hit rate, hits ÷ (ran + hits), live of the hits seen so far),
    `36 ok · 1 failed`, a row for each cache kind with hits (`action cache`,
    `disk cache`, `remote cache`, their counts in one column), `internal`,
    and at the end `N evaluated only`, what Bazel evaluated but neither ran,
    took from a cache, nor counted internal (unchanged, blocked by a
    failure, or made by an identical action); while it runs, what runs and
    is pending. No part has a glyph; what went well (built, passed, ok) is
    green and what failed red in all three groups, where they count any. `?`
    explains every word.
- **Tabs**, numbered: Console (the task's whole output, colours kept, each
  successful action's output folded to a count), Failures (one row per
  entry of the failure summary, its excerpt under it; Enter opens its log,
  `]`/`[` steps the rows, `}`/`{` the attempts, shards and runs; `a` lists
  the actions that wrote output), Metrics (each kind of action with what
  makes it up a level in: runners, the action cache's misses, internal
  mnemonics; targets, tests and timings, the critical path among them),
  Details (the invocation as the Aspect Web UI's Details tab
  lays it out: status, times, directories, workspace status, the explicit
  command line, and the parsed startup and command options an rc file or
  the CLI gave, not those Bazel set itself; secrets redacted), and
  Tips (`s` silences one in `~/.aspect/config.json`).

Keys (`?` lists those that apply now): `↑`/`↓` or `k`/`j` scroll, the wheel
three lines, `u`/`d` and Ctrl+`u`/`d` half a page, Page Up/Down, `b` and Space
a page, Shift+`K`/Home the top and Shift+`J`/End back to following; Tab and
Shift+Tab cycle the tabs; Esc goes back a step. Ctrl+F or `/` searches with a
regular expression (smart case unless Ctrl+T, whole words with Ctrl+B; Tab
filters to the matches; `n`/`N` step). `e` shows every line, errors and
warnings, or errors only; `w` cuts long lines rather than wrap them (a log's
and a peeked file's too); Ctrl+O unfolds every fold; `z` gives the console the
whole screen. A click on a path peeks at the file, `o` opens it in your editor
(`editor` in `~/.aspect/config.json`, or `--console:file-hyperlink-format`)
and `O` picks another; a drag selects and copies; `m` gives the mouse back to
the terminal
(`--dashboard:mouse=false`). `q` twice (the first asks; Esc keeps the build) or
Ctrl+C cancels the build; once it has ended, `q` leaves.

`h` opens the History screen: the live build first, then the runs the task
history keeps that started Bazel in this workspace (or those of the
`History` feature's `default_tasks`), newest first (`f` cycles builds,
failed builds and all runs, `e` failed builds only; `w` this workspace or
every one). Enter
opens a run as the dashboard showed it, read back from the build events and
output the history kept, its failures' logs the history's own copies; `q`
goes back to the list, and the list's Esc back to the live build, which goes
on meanwhile. While browsing, a second Ctrl+C cancels the live build, and a
task that ends keeps the screen up until you are back on it, whatever
`stay` says. `aspect history browse` is the same screen on its own.

When the task ends the screen stays up until `q`, Enter or Esc
(`--dashboard:stay=always`, the default); `failure` counts down ten seconds
when nothing failed, `never` leaves at once. The scrollback then gets the
task's output, the flaky tests, the results pages and the failure summary
(`── Failures (N) ──`, capped by `--console:recap-max`), which is never in the
screen's Console tab. A prompt, or a child marked `interactive(True)`, gets
the terminal back while it runs; an unmarked child reads `/dev/null`, so
mark a spawn interactive if it may prompt. `--dashboard:actions=all` (the
default) has Bazel report every action, so Results can tell them apart while
the build runs; `failed` reports only the failures.

### GitLab lint comments

`GitlabLintComments` is the GitLab counterpart to `GithubLintComments`: it posts `aspect lint` findings as inline GitLab Merge Request diff discussions, rendering a one-click suggestion block on any finding that carries a `rules_lint` fix patch. It fires on `aspect lint` task updates whenever a GitLab MR context is detected — the same detection the other GitLab features use (`CI_MERGE_REQUEST_IID` on GitLab CI, or the `ASPECT_GITLAB_*` overrides for Aspect Workflows runners on other hosts) — and authenticates with the Aspect GitLab App token (requesting the `api` scope) through the same token flow as `GitlabStatusComments`.

Config knobs:

| Knob | Default | Notes |
|------|---------|-------|
| `max_pr_comments` | `25` | Maximum MR discussions posted per run. Errors are prioritized over warnings, then notes; excess findings are dropped from the MR but still drive the lint task's exit code. Set to `0` to disable posting while keeping exit-code behavior intact. |
| `findings_destination` | `auto` | Not a feature knob: set `aspect lint --findings-destination` — see [`lint`](#lint). |
| `only_annotate_changed_regions` | — | Shared knob; findings outside the displayed MR diff hunk are not posted. |

Behavior notes:

- **De-duplicates across reruns.** Re-running the lint task replaces stale annotations at the same position rather than stacking duplicate discussions.
- **Auto-resolves on a clean pass.** On a genuinely clean lint pass (no findings), prior Aspect-owned lint threads are auto-resolved — a GitLab-only affordance the GitHub path lacks (GitHub PR review comments have no native resolve).

## Per-kind result libraries

| Library                                | Public API                                                                        | Used by |
|----------------------------------------|-----------------------------------------------------------------------------------|---------|
| [lib/bazel_results.axl](lib/bazel_results.axl) | `init_data`, `process_event`, `render_check_output`, `compute_reproducer_command`, `resolve_aspect_url`, `build_summary_data`, `build_details_data`, `SHARED_DETAILS_BODY_TEMPLATE` | build, test (and as the base for the others) |
| [lib/lint_results.axl](lib/lint_results.axl) | `init_data`, `accumulate`, `render_check_output`, `compute_annotations`, `chunk_annotations` | lint |
| [lib/format_results.axl](lib/format_results.axl) | `init_data`, `render_check_output`, `format_summary_title` | format |
| [lib/gazelle_results.axl](lib/gazelle_results.axl) | `init_data`, `render_check_output`, `gazelle_summary_title` | gazelle |
| [lib/delivery_results.axl](lib/delivery_results.axl) | `init_data`, `add_result`, `render_check_output`, `delivery_summary_title` | delivery |

Each `*_results.axl` derives its `init_data()` from `bazel_results.init_data()` (so `process_event` can populate the full bazel state) and appends `SHARED_DETAILS_BODY_TEMPLATE` to its task-specific top section so the rendered details body has the same Targets / Build Metrics / Invocation / Workflows Runner / Workspace Status / Build Metadata / Options-parsed sections everywhere.
