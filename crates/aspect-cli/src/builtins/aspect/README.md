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
- captures the gRPC sink's invocation UUID into `results["sink_invocation_id"]` immediately after `ctx.bazel.build(...)` returns so the **Aspect Workflows** link surfaces in the live annotation rather than only on completion, and once the sinks are done moves it to the last run Bazel made of the build (`last_sink_invocation_id`),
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

Per-linter strategy — `--linter-strategy=<linter>=<strategy>` overrides `--strategy` for one linter; repeat it for more. Linter names are the rules_lint names listed on the `Linters` line (`ruff` matches `AspectRulesLintRuff`), case-insensitively, and the override applies to that linter's findings, patches, suggestions, and process failures. A malformed entry, an unknown strategy name, or two entries naming one linter fails before the build, and a linter that produced no output this run is noted under the `Linters` line. When change detection fails, a run whose `--strategy` or any override is `hold-the-line` or `hold-the-file` fails before the build; `hard` and `soft` don't need the changed files. The Strategy row shows the overrides that differ from `--strategy`, e.g. `hold-the-line (ruff: hard)`.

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
- `release_rc`: the `bazel.Bazelrc` the release build runs under (read-only).
  The build also gets the `BazelTrait.rc_flags` hooks' flags, such as the
  deployment's cache and BES auth (its credential-helper flag), passed per call
  rather than through this rc. A factory that runs its own Bazel call under `release_rc`
  passes them as that call's `flags`:
  `flags = bazel_rc.hook_flags(ctx, plan.release_rc, "build")`.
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

## execlog

[`execlog.axl`](execlog.axl) · read Bazel's compact execution logs (`--execution_log_compact_file`), with the analysis in Rust (`crates/bazel/src/execlog/analysis`) behind `bazel.execution_log.diff`, `summary` and `spawns`, and the text in [`private/lib/execlog_text.axl`](private/lib/execlog_text.axl).

```sh
aspect execlog diff <old> <new>          # why spawns that should have hit the cache did not
aspect execlog diff a.zstd b.zstd --show=all --output=json
aspect execlog report <log>              # caching, runners, time by mnemonic, slowest, failures
aspect execlog list <log>                # every spawn, one per line
aspect execlog repro //pkg/...           # build twice from scratch and diff: nondeterminism
aspect execlog capture //pkg/... --log=execlog.zstd   # build once from scratch, keep the log
```

A log is a file, or a run in the task history by its task ID (or the start of one) with `#<n>` for its `n`th build, by default its last that kept a log: the history keeps the logs of each run's newest builds, until a prune takes its files. A build in a warm output base leaves out of its log what Bazel's action cache answered, so two logs compare best when both builds started from a fresh output base, as `repro`'s and `capture`'s do.

`diff` pairs the spawns of the two logs by primary output (a test by its `test.log`). Spawns left over pair when their outputs differ only in an output directory (`bazel-out/<config>/`) one log has and the other lacks, as a configuration change renames it (`-c opt`, `--platform_suffix`, a transition); that rename is then a cause of its own, and paths, arguments and environment values are compared as if renamed. `diff` skips the pairs whose fingerprints match and compares the rest only as deep as their action keys say they differ: two spawns with the same action digest are not searched for input changes, and a digest only one log records says nothing. Each spawn that moved is then a cause, when something of its own moved (an argument, an environment variable, whose values are shown as hashes, a platform property, an attribute, a source or tool input, an output it declares), or an effect, when all that moved is inputs that other moved spawns, or a rename, wrote; an argument that only names a path that moved is no cause of its own. Each cause is listed with what moved and how many spawns it invalidated, by mnemonic, causes that changed the same way as one; `--show=all` lists each, and the effects too. A spawn whose action key held while its exit code moved is flaky, and one whose outputs alone moved nondeterministic; a test whose outputs alone moved, and its XML report, whose arguments carry the test's duration, are expected differences, which `--fail-on=changes` does not count. A runfiles tree is compared once, by its contents, as a node of its own, however many spawns read it. A log that reads outputs only the other log records a spawn for, as one from a warm output base does, is called out. Two logs made with another digest function or runfiles layout are refused.

`repro` resolves the rc as `build` does and runs two builds one after the other. Each gets `--output_base` in a fresh folder, which wins over an rc `startup --output_base`, and `--noremote_accept_cached --noremote_upload_local_results --disk_cache=` after the rc's own flags, so a `--config` cannot turn a cache back on. It stops each build's server and removes its output base once the build ends, then diffs the two logs, which it keeps. It exits 1 on any change (`--fail-on=changes` by default) and 2 when there is nothing to compare.

`capture` runs one such build and writes its log to `--log`, exiting with Bazel's exit code. Both put their output base beside the one the startup options name, when they name one, as an Aspect Workflows runner's do: it shares the runner's disk and `--output_user_root`, so the install base and downloads are reused. Otherwise it goes in the temporary directory ([`private/lib/execlog_scratch.axl`](private/lib/execlog_scratch.axl)). `capture`'s is `<output base>-execlog`, or one in the temporary directory named for the workspace's path, emptied before the build. An action that records its absolute path is no difference between two captures that built at one path; where checkout paths or temporary directories differ, as on Buildkite and GitLab runners, the recipes name the output base (`aspect --output_base=/tmp/aspect-ci execlog capture`), and one machine runs one capture at a time in it. `repro`'s two are new random folders, so such an action shows. Neither fires `build_start` or `build_end` hooks, so `ArtifactUpload`'s `upload_exec_log` does not apply; it could not pass a log between jobs anyway (the same artifact name from two GitHub Actions jobs, a per-run file name on GitLab, artifacts no later CircleCI job reads). Each CI passes the log on its own way, as in these recipes (also in `aspect execlog capture --help`); [`.github/workflows/execlog-ci.yaml`](../../../../../.github/workflows/execlog-ci.yaml) runs the GitHub Actions one on this repository. The Buildkite, GitLab CI and CircleCI recipes assume `aspect` is on the PATH, as the CI's other jobs install it.

GitHub Actions:

```yaml
jobs:
  capture:
    strategy: {matrix: {side: [a, b]}}
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: aspect-build/setup-aspect@v2026.45.0
      - run: aspect execlog capture //... --log=execlog.zstd
      - uses: actions/upload-artifact@v7
        with: {name: "execlog-${{ matrix.side }}", path: execlog.zstd}
  compare:
    needs: capture
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: aspect-build/setup-aspect@v2026.45.0
      - uses: actions/download-artifact@v4
        with: {pattern: "execlog-*"}
      - run: aspect execlog diff execlog-a/execlog.zstd execlog-b/execlog.zstd --fail-on=changes
```

Buildkite:

```yaml
steps:
  - key: capture-a
    command: aspect --output_base=/tmp/aspect-ci execlog capture //... --log=execlog-a.zstd
    artifact_paths: execlog-a.zstd
  - key: capture-b
    command: aspect --output_base=/tmp/aspect-ci execlog capture //... --log=execlog-b.zstd
    artifact_paths: execlog-b.zstd
  - depends_on: [capture-a, capture-b]
    command: |
      buildkite-agent artifact download "execlog-*.zstd" .
      aspect execlog diff execlog-a.zstd execlog-b.zstd --fail-on=changes
```

GitLab CI:

```yaml
capture:
  parallel: {matrix: [{SIDE: [a, b]}]}
  script: aspect --output_base=/tmp/aspect-ci execlog capture //... --log=execlog-$SIDE.zstd
  artifacts: {paths: [execlog-$SIDE.zstd]}
compare:
  needs: [capture]
  script: aspect execlog diff execlog-a.zstd execlog-b.zstd --fail-on=changes
```

CircleCI:

```yaml
version: 2.1
jobs:
  capture:
    parameters: {side: {type: string}}
    machine: {image: ubuntu-2404:current}
    steps:
      - checkout
      - run: aspect execlog capture //... --log=logs/execlog-<< parameters.side >>.zstd
      - persist_to_workspace: {root: logs, paths: [execlog-<< parameters.side >>.zstd]}
  compare:
    machine: {image: ubuntu-2404:current}
    steps:
      - checkout
      - attach_workspace: {at: logs}
      - run: aspect execlog diff logs/execlog-a.zstd logs/execlog-b.zstd --fail-on=changes
workflows:
  execlog:
    jobs:
      - capture: {name: capture-a, side: a}
      - capture: {name: capture-b, side: b}
      - compare: {requires: [capture-a, capture-b]}
```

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

[`history.axl`](history.axl) · `aspect history list`, `aspect history info <id>` and `aspect history open <id>`: the tasks run on this machine, from the record each run keeps in the task history (`task.json`), read through `ctx.std.history`. Every task gets a record when it starts, a repo's own in `.aspect/` included, unless it is declared with `task(keep_history = False)`, as the `aspect history` tasks are. The history keeps one folder per Aspect workspace (the root `config.axl` and the tasks hang off, `std.env.aspect_root_dir()`: the closest `MODULE.aspect` or `.aspect/version.axl`, else the Bazel workspace), so a Bazel sub-workspace's runs go with the rest; the folder is named by the MD5 of the workspace root's resolved path. A run outside any workspace goes in the folder of the directory it ran in. Each folder's `workspace.json` names it: `root`, `created`, `"workspace": false` outside any workspace, and, for a workspace or directory in a git repository, `repo`, its common git directory, the same for a clone and its worktrees, and `origin`, its `remote.origin.url` with any user information left out (an ssh URL's bare user name kept). git runs only when these are missing, when the repository is gone or its `config` changed (so a git command that writes `config`, such as deleting a branch, setting an upstream, `git switch` to a remote branch or `git submodule sync`, has the next task ask git once), a day after git could not tell (`"repo": null` and `checked`), or when where the checkout's `.git` leads changed (`git_link`: a `.git` file's contents or a `.git` directory's resolved path, links followed), as when a worktree is pointed at another repository; no time on `.git` counts. A workspace no longer in a git checkout loses `repo`, `origin`, `checked` and `git_link`, without asking git. The record holds its command line, where it ran (directory, git branch and commit), how it ended, and each Bazel invocation with the counts and failures from its build event stream, each failure pointing at the logs `History` kept for it. Wherever a command line is shown (`aspect history`, the TUI, the `--announce-bazel-rc` and `--announce-bazel-command` lines, check runs), and in each Bazel invocation's flags as the record keeps them, it is redacted: the header and env-passthrough rules of the build event stream, URL credentials (a login, or a query parameter named like a secret, `?token=…`), the value of any setting whose name holds `token`, `password`, `secret`, `credential`, `auth`, `key`, `header`, `cookie`, `session`, `passwd` or `pwd` (`--define=API_TOKEN=…`, `--copt=-DPASSWORD=…`, `--bazel-flag=--define=API_TOKEN=…`, and the next `--test_arg=` after `--test_arg=--password`; never a commit's author or message given as `COMMIT_AUTHOR`, `COMMIT_AUTHOR_NAME`, `COMMIT_AUTHOR_EMAIL`, `COMMIT_MESSAGE`, `BUILDKITE_BUILD_AUTHOR`, `BUILDKITE_BUILD_AUTHOR_EMAIL` or `CI_COMMIT_AUTHOR`), a `.bazelrc` entry's (`--default_override=0:<section>=<flag>`) as the same flag typed, and any flag declared `args.string(secret = True)`. The record keeps the command line as typed, to run it again, until a prune takes the entry's files. Each Bazel invocation's build events are kept too, as a copy of the stream, which the TUI shows live and reopened. A value that reaches Bazel's own command line from the TUI's prompt (`--define=foo=$V`) or a secret flag is scrubbed from every event of that copy. The copy's command lines, parsed options, action command lines, build metadata, workspace status and make variables are redacted as a shown command line is, and every event is then scrubbed of the secrets they hide, wherever the same text is in the copy: a URL login's password of 8 characters or more, and a hidden value (a header's, a URL's secret query value such as `?token=…`, a secret-named setting's, from a `.bazelrc` too) that is one word of 8 characters or more, or one such word after an auth scheme (`Bearer …`). Not scrubbed, though still hidden wherever a command line is shown: a secret with a `/` or `:` in it (`/path/creds.json`), one that starts with `@` or `-`, one of lowercase letters, `_` and `-` only (`correcthorsebattery`), one of digits, `.`, `-`, `_` and `+` only (`20240101`, `1.2.3`), a value of several words, what follows a secret-named first word (`--test_arg=--token x y`), and a value hidden only for its env var being off the allowlist. So a label, a path or a lowercase word holding the same text (`//production:app`, a target named in a commit's subject) stays intact in the copy; a secret-named setting's mixed-case word, file name or version with letters (`TOKENIZER=SentencePiece`, `TLS_KEY=server.pem`, `API_KEY_VERSION=v2.0.1-rc1`) is scrubbed wherever the same text is; an event that cannot be rid of one is left out of that copy. Each such run also keeps its whole output, its secret flag values redacted: `output.log` as plain text and `output.ansi` with its colour. A build without a console processor (a task's `ctx.bazel.build` without `output =`) writes to the terminal directly and is not kept, nor is what `bazel run`'s program writes. A run's output and its builds' files are its files, under the history's size budget. A task that runs Bazel many times (a `--watch` session) keeps only its newest 10 Bazel invocations, their files (`bazel/<n>/`) and their records, however long it runs: an older one leaves its run's record once its upload is over, then its files go, the record summing up those it dropped (`dropped`: how many, their numbers, how many failed, their counts), which `aspect history info` lists as one line before the rest (`Bazel 1-14 dropped (14 builds)`). A long session also prunes the rest of the history as it goes: every build starts a prune unless one ran within `Retention::every` (10 minutes), never touching its own entry. When the budget removes a run's files, its record stays, its command line redacted on disk; records alone are kept for 90 days, 5,000 at most in each workspace and 20,000 in all. `aspect gc` removes a workspace's folder once the workspace is gone and its newest run is 90 days old, as after a deleted worktree; one on a volume not mounted stays until it is back (the mount point its root was under is noted in `workspace.json`, `mount`). A folder is renamed aside before it goes and put back if a run came into it meanwhile. A run that kept no files keeps its command line as typed (readable by its user alone) until its record goes.

`list` lists the Aspect workspace you are in, another with `--workspace=<dir>` (a directory in it, however spelled, resolved as the CLI finds its own root), or every one with `--workspace=all` (or `*`, the runtime's own `ctx.std.history.ALL`; a directory named `all` is `./all`), each line then naming its workspace, and its Bazel sub-workspace where one applies (`proj/e2e`); one workspace's list with any run in a Bazel sub-workspace names each run's (`e2e`, `.` for the workspace's own root). By default it lists the runs that started Bazel, or, when `config.axl` names tasks (`ctx.features[History].args.main_tasks = ["build", "test", "deploy"]`, each as typed after `aspect`), the runs of those; `--all-tasks` lists every run, and `--kind` (a task as typed, or its kind) or `--builds` (runs that started Bazel) lists those instead. An empty list says why, and how many runs `--all-tasks` lists, and names a default task no run anywhere is a run of. It also filters by outcome (`ok`, `failed`, `error`, `cancelled`, `replaced`, `running`, `abandoned`) and git branch. `info` finds a run by its ID, or the start of one, in any workspace, and names the runs a start several IDs share. `open` finds one as `info` does and opens it in the terminal UI's run view, as it ran, whatever the `console.tui` setting (it execs a bare `aspect` with `ASPECT_TUI_OPEN` naming the run; Esc there, which the keys row calls `Esc exit`, leaves the TUI, and `history open <id>` typed at the TUI's own prompt opens it in place to view, Esc back to the pane, the TUI staying in the workspace it is in, a `--tui=false` typed with it left out as the prompt leaves out every `--tui` word); where the TUI cannot open (`--tui=false`, a pipe, CI, a coding agent, `TERM=dumb`, a small terminal: `std.history.open_refusal`, the whole reason) it refuses, saying why and pointing at `info`, and exits 2. The line that ends a task that kept a run (`INFO: Full logs and results: …`), the failure summary's `… and N more failures` and a screen's dump name `aspect history open <id>` where the TUI could open on the terminal, as the CLI judges it at its start (`std.term.tui_can_open`, the terminal alone: a `--tui=false` on the run changes nothing there, as `open` would still work), and `aspect history info <id>` anywhere else; the TUI's own lines name `info`. `list` and `info` print times in local time (their `--output=json`, as the record has them, in UTC) and nothing around what they show, and say when a newer aspect wrote a run they cannot read. Each record from `ctx.std.history` names its builds' kept event streams (`build_events`), which `bazel.build_events.read(path)` replays as the same `BuildEvent` values a live build yields, so code written for a build's events reads an earlier build's. Each also names, as its `option_origins_file`, the JSON its folder kept of that build's options and where each came from (the TUI's Details tab reads it; see below). `ctx.std.history.read_output(record)` reads a run's output back as it was shown (its `output.ansi`), each line as a live build's `output_feed()` gives it, None when the run kept no console, and fails when one was kept but cannot be opened or read (the TUI then opens the run with why in its Output); with `head = N` it reads the whole file for its first `N` lines, its last `limit` lines (`N` unless given) and exactly how many came between (the TUI's pane folds a run so), `census()` counts the runs kept (`census(since = record["dir"])` only those from the newest down to that run), and `builds_kept()` gives how many of a task's newest Bazel invocations it keeps (each build carries its `number`, which counts the dropped ones). `list` and `census` read the current run's workspace unless given a directory (`workspace = <dir>`, resolved to its workspace as the CLI finds its own) or `ctx.std.history.ALL` (`"*"`) for every one (the CLI's word `all` is refused unless it names a directory); `census` also gives the root it read (`workspace`); `list(kind = ...)` takes a task as typed or its kind, and `list(tasks = [...])` keeps the runs of those tasks; `default_filter(tasks = [...])` gives the `list` arguments for the default listing (`history_settings.default_filter(ctx)` passes the History feature's `main_tasks`); `get(id)` gives `{"ambiguous": True, "matches": [...]}` for a start several IDs share; and `workspaces(repo = None, dirs = None)` lists each workspace's `workspace.json` (only the folders `dirs` names, read alone, when given), with its folder, its newest run and when that started, the one used most recently first, `repo` naming any checkout of a repository or its common git directory. What a list shows is [`private/lib/history_query.axl`](private/lib/history_query.axl)'s, which `aspect history` and the TUI both lay out: `query` (the `list` arguments for a workspace, the default listing, `--kind`, `--builds`, `--all-tasks`, an outcome, a branch and a limit), `row` (a run's ID, task as typed, command line, outcome, conclusion and error, times, build and failure counts, results pages, branch, commit and dirtiness, its Aspect workspace and the Bazel workspace it ran in, repository, and when its files were pruned), `places` (the workspace column: each workspace's name in every workspace's list, `proj/e2e` for a Bazel sub-workspace; the sub-workspace, `e2e`, in one workspace's list with any run in one), `outcome` (as the runtime decides it: `ok`, `failed`, `error`, `cancelled`, `replaced`, `running`, `abandoned`), `empty` (what an empty list says, a default task no run anywhere is a run of, and how to list what the default hid, `--all-tasks` or a screen's keys), `resolve` (a run by its ID, the start of one or its folder, ambiguity included) and `workspaces` (each with its name, told apart from the others', and whether its root is gone, by the runtime's rule). `aspect history`'s own runs are not kept, nor is anything of a task declared with `keep_history = False`: `ctx.std.history.entry()` is None, the failure summary names no `aspect history info`, and its builds' logs go to the temp dir. A build's raw console log there (`aspect-console-*`) stays when the build failed or its console hid lines, named the log itself or cut it short, named as a kept log is; otherwise, and for a build never waited for whose console needed nothing, it is removed when the task ends and named nowhere (`build.output_log_kept`). A task with its own `bazel.output.processor` and no failure summary has its console name the log, so it keeps the folder on every build. `aspect gc` removes your own a week old. A task ID (`--task:id`) is checked against the history only for a task that keeps one.

A build's `option_origins_file` holds one object: `options`, each option the task's rc and its call's `flags =` gave Bazel, in the order Bazel applies them (`{"option": "--jobs=8", "kind": "rc_file", "path": ".bazelrc", "line": 12, "section": "build:ci", "requested_by": [0]}`); `requests`, the `--config` requests that expanded them, each once (`{"flag": "--config=ci", "config": "ci", "kind": "command_line"}`), which an option's `requested_by` names by index, innermost first; `omitted`, how many options were left out: all from the 501st, or from the first that would take the options past 256 KiB of JSON (`requests` and `requested_by` not counted), so the last of a flag listed is still the one Bazel keeps among them; and `rc_read_by_bazel`, true where no rc was rendered and Bazel read its rc files itself, `options` then holding only the call's own flags. An origin's `kind` is `rc_file` (with `path`, relative to the workspace or `~/`, `line` and `section`), `command_line` (with `arg` and `typed_as` when typed through a task arg), `trait`, `hook` or `transform` (with `field`, `BazelTrait.extra_flags`, `BazelTrait.rc_flags`), `configured_arg` or `task_default` (with `arg`), `call_flags` (added by the task) or `unspecified`. Values are redacted as a screen shows flags and cut at 2 KiB, a cut one ending in `…`; every word is scrubbed of the run's secrets; and the flags the runtime adds itself (the event file, the profile, the console's capture flags a call carries) and the CLI's requests to itself are left out. A prune of the run's files removes it.

## settings

[`settings.axl`](settings.axl) · `aspect settings`: your own settings, kept under `"settings"` in `~/.aspect/config.json`, beside the `deployments` that `aspect auth` manages:

```json
{
  "deployments": [ "..." ],
  "settings": {
    "console": { "editor": "none", "tui": "auto" },
    "theme": { "name": "colorblind", "appearance": "dark" },
    "tips": { "silence": ["server-crash"] }
  }
}
```

Keys are dotted paths under `"settings"`: `console.tui`, `console.editor`, `console.write_link_urls`, `theme.name`, `theme.appearance`, `theme.bazel_colors`, `theme.show_icons`, `theme.show_logo`, `theme.color_depth`, `theme.roles`, `themes` and `tips.silence`. `"theme": "<name>"` is shorthand for `{"name": "<name>"}`: `set theme <name>` is `set theme.name <name>`, a theme with its name alone is written as the string, and setting another field makes it an object. `unset theme` removes the whole theme and `unset theme.<field>` that field alone. Settings are read under `"settings"` alone, once a run: a long-running task (the terminal UI, a `--watch` session) does not see a hand edit to the file until it restarts, though it sees its own writes. A key under `"settings"` that no reader reads is a warning, once a run, before the task's own output: `~/.aspect/config.json "settings"."editor" is not a setting; did you mean "settings"."console"."editor"?`. Any other top-level key but `deployments` is ignored, unsaid. A setting's old flat name typed as a key (`editor`) names the key it is now (`did you mean "console.editor"?`). A repository's `.aspect/config.json` is read the same way, for every setting, to set it for the team: yours wins over the repository's, which wins over a `config.axl`'s, and `tips.silence` is the union of both files' lists (and of a `config.axl`'s and `--tips:silence`). The repository's file comes with a clone, so it is read as untrusted: its `console.editor` takes no URL template, its themes and role overrides are checked as yours are, and a warning quotes its values with control and bidirectional characters escaped.

- `aspect settings set <key> <value>` writes a setting, creating the file when missing; `unset <key>` removes it. A write that a file's shape stops (`"settings": 3`, a `tips.silence` that is no list) says so once in full: in its error, or, where a warning before it already said so, in an error that refers back to it (`nothing written: ~/.aspect/config.json "settings" is not an object, as warned above`). A write that fails on its value says that, and no warning is lost: the file's shape, the other file's and a bad entry are still said. A value is checked by the rules of the setting's reader, and an unknown key or a bad value names the valid ones (with a "did you mean") and writes nothing. Each write is locked and atomic, and keeps every other key.
- `aspect settings add <key> <value>...` and `remove <key> <value>...` edit a list setting (`tips.silence`), each value once.
- `--repo` makes `set`, `unset`, `add` and `remove` write the repository's `.aspect/config.json` instead, to commit for everyone, under the same rules. It takes every setting; the one it takes less of is `console.editor`: `auto`, `none` or an editor's name, never a URL template. Outside a repository it fails, saying so.
- `aspect settings get <key>` writes the setting's value for this run to stdout, and where it comes from to stderr.
- `aspect settings show [--output=json]` lists every setting with its value for this run and every source that sets or changes it, highest first: `flag` (`--console:file-hyperlink-format`, `--console:write-link-urls`, `--tips:silence`), `env` (`ASPECT_FILE_HYPERLINK_FORMAT`, `ASPECT_WRITE_LINK_URLS`, `ASPECT_THEME`; for `theme.color_depth`, `NO_COLOR`, `CLICOLOR=0` and a `TERM` unset or `dumb`, which turn colour off, and the depth `COLORTERM` or `TERM` gives where the files' `auto` leaves it to the terminal), `user_config`, `repo_config`, `config_axl` (`ctx.features[Console].args.file_hyperlink_format`, `ctx.features[Console].args.write_link_urls`, `ctx.features[Tips].args.silence`, `ctx.theme`) and `default`, and what each setting takes (`takes …` in the text, `accepts` in the JSON); a variable that decides by being unset or empty reads "no TERM in the environment" (`"absent": true`), `theme.show_icons` and `theme.show_logo` unset are the theme's own, each one's `default` naming the theme (`name`: "the aspect theme's own"; `in_place` for a theme written in place: "your theme written in place"), a value its reader skips says why (`ignored`), and a setting whose feature is off for the task says so (`"feature_enabled": false`, `tips.silence` with Tips off). A list joins every source; any other setting is its first source not ignored. A valid value that leaves it to the next says so (a file's `auto` depth: `auto: the terminal decides`, or `auto: the repository's file decides` in yours above a depth in the repository's, `"defers"` in the JSON), not ignored. An object setting's value is its sources' objects merged as the theme merges them, a higher source's on top (`theme.roles`' `dark` and `light` role by role), and its text is its names, counted (`3 overrides: error (dark), accent (dark), info`), or `(none)`. The JSON document is `{schema_version, user_config_path, repo_config_path, settings: [{key, kind, value, accepts, sources: [{source, value, path?, name?, in_place?, absent?, defers?, ignored?}], feature_enabled}]}`, `kind` being `value`, `list` or `object`.
- `aspect settings path [--repo]` writes the file's path to stdout.

| Key | Takes | Default | Read by |
|-----|-------|---------|---------|
| `console.tui` | `off`, `auto` | `off` | whether a command opens the terminal UI (`--tui` decides for one run) |
| `console.editor` | `auto`, `none`, an editor's name (`vscode`, `cursor`, `zed`, ...), or in your own file (not the repository's) a URL template over `{path}`, `{line}`, `{column}`, `{host}`; never `file://` | `auto` | what a link to a file opens (the `Console` feature's `file_hyperlink_format`) |
| `console.write_link_urls` | `auto`, `never` | `auto` | whether each link's URL is written beside it in Terminal.app (the `Console` feature's `write_link_urls`) |
| `theme.name`, `theme.appearance`, `theme.bazel_colors`, `theme.show_icons`, `theme.show_logo`, `theme.color_depth` | as [`docs/themes.md`](../../../../../docs/themes.md) says | `aspect`, `auto`, `theme`, the theme's (else `false`), the theme's (else `false`), `auto` | the colour theme |
| `theme.roles` | an object of role overrides, written in the file itself | | the colour theme |
| `themes` | an object of themes by name, written in the file itself | | the colour theme |
| `tips.silence` | tip ids, through `add` and `remove` | | the `Tips` feature |

Every subcommand prints only its answer (the `answer` console preset), and a failure ends on the verdict.

---

## The Aspect terminal UI

[`private/task/tui.axl`](private/task/tui.axl), [`private/tui/`](private/tui) · a terminal app for your builds: one full-screen pane of your commands, each build in its run view while it runs, and History. The TUI is new and experimental: a plain `aspect <task>` never opens it unless you ask.

- A bare `aspect` on a terminal opens it, full-screen on the terminal's alternate screen; leaving it prints a recap of the commands you ran to your scrollback. `aspect --tui=false` prints the help instead.
- `aspect <task> … --tui` opens it with that command running, and exits with that run's exit code once you leave, so `&&` stays honest. The flag may come anywhere before `--`; `--tui=false` opts out for one run.
- The `console.tui` setting in `~/.aspect/config.json` sets whether a command opens it: `"off"` (the default) only with `--tui`, `"auto"` for every task that keeps history, on a terminal it can take, unless `--output=json` makes the run's output a program's. Any other value is warned about once and read as `"off"`. `aspect settings set console.tui auto` writes:

```json
{ "settings": { "console": { "tui": "auto" } } }
```

It never opens on CI, under a coding agent, off a terminal, with `TERM` dumb or unset, or on a terminal under 40x12. There a bare `aspect` prints the help and the command runs plainly, with the same output and exit code. On a terminal, a bare `aspect` says why first, on stderr (`the TUI did not open: TERM is dumb`, or `a task or config file did not load`), and a `--tui` you typed does too (`ignored --tui: a coding agent is running this`); off a terminal or on CI both are silent.

**The pane.** A title bar, the one History and the run view head their screens with (reverse, bold: ` aspect` at its left, in the same column as History's, the version, `v…`, at its right, cut before the name where the screen is narrow; where commands run is the prompt box's to say), then one scrollable pane of blocks, then the prompt in a rounded box: `⬢ aspect` (the mark in the accent, `aspect` dimmed) and the line you type after it, wrapped onto more rows as it grows (a pane with no run in it, the welcome card alone or a switch's line, shows a dimmed example, `build //...`), the box's top border naming where commands run, right-aligned (`── ~/repo · main ─╮`, then `· from ~/other` after a switch; where it does not fit, the `from` dropped first, then the branch, then the folder cut from the left, its `(switched)` kept). Under the box, a notice (`! switched from ~/other · ← ← Enter goes back`, until a command runs, its path cut from the left where it does not fit, keeping 8 cells at least, the keys shortened to `· ← ← Enter` before that; History and Workspaces show it too, above their keys rows, and the run view without the keys that act elsewhere, `! switched from ~/other`), then the keys row, a note at its right end. The pane of the workspace the TUI launched in starts with a welcome card under a blank row, on every launch (the Aspect mark in the accent, or the theme's own logo and tagline, beside `Aspect CLI`, its version, and links to the docs, `aspect.build/go/cli`, and the source on GitHub; under 55 columns (for the Aspect mark; a wider logo needs more) the mark with the links as the words `Docs · GitHub`; where the name and version do not fit beside the mark (only a development build's longer version, `v2026.48.100-dev+abc1234` needing 49 columns: a release's fits in the 40 the TUI needs at least), or on a short screen, with fewer rows between the title bar and the prompt at rest than the mark's rows and 8 more (12 for the Aspect mark) (so typing a long line never changes it), `Aspect CLI  v<version>` and `Docs · GitHub` alone; where no colour is drawn the name bold and the links underlined); the pane opens at its foot, so the card shows at launch only where there is little history, and above it otherwise. Then what the workspace ran before (its last 100 runs, oldest first, a divider at each change of day), then each command you type, under a divider naming today where the last one names another day (and a new one past midnight): a block of its input line (`~/repo ⬢ aspect build //app/...`, a deep folder cut from the left to a third of the row so the command always shows, the mark and `aspect` as the prompt has them, on a subtly tinted background; bold after `›` where the screen draws no colour; a drag over it, the run view's `y` and the exit recap copy plain `aspect build //app/...`, which pastes into a shell), then, for a small task, its output as it comes, folded past 40 lines (`… N more lines`, its newest 3 after), and its line where its output does not say how it ended (refused before its task started, a bad flag, killed). A run that starts a Bazel build, or a task declared `task(display = "view")`, opens its run view (below) at that point; its block shows one live line while it goes (`▶ 3,830 of 8,563 actions done · 1m12s`), then its recap: its line (`└ ✗ exit 1 · 2 failed · 3 blocked · 41.2s · 4abdb61f`: what failed itself, targets and tests, and the targets not built for another's failure, over all the run's builds: the rows it lists counted, each label once, a label failed in one build and blocked in another counted failed; the same on every line: the pane, its earlier runs, `aspect history info` and the view's header for a run of more than one build, while the view's Failures badge, folded build rows and Results count the build shown; a record an older CLI kept has no such pair, so its line counts every failed target as its own, while its view, reopened, counts again from its build events, so the two can differ) and up to three failures, from its record, as the next session's pane shows it. Every build a run the TUI shows starts has its build event stream, whether the task asked for one or not, so its failures and recap read the same with a record and without one; under the TUI, a `--build_event_binary_file` in your own `.bazelrc` is outranked by the CLI's flag and not written (one in the task's flags or `rc` still is). Earlier runs follow the same rule. A run that hands over to a program (`exec()`) shows the program's output as its own lines, live and in its record, so the next session's pane and History show it too. A line of the run's own, or Bazel's, longer than 64 KiB is cut there and ends with `…`, live and reopened; the run's `output.log` keeps it whole. A run stopped by force (Ctrl+C twice) reads `■ cancelled` for the session. One command runs at a time (Bazel locks its output base per command): while one goes the prompt is disabled, its command in the box with, at the box's right end, the spinner and how far it is (`⠹ 1,204 of 3,980 actions · 1m03s`); the keys row reads `Enter view · ^C stop · ← history · ? keys` (`← history` the one that goes where the row is narrow), and another key says `run in progress · ^C to stop`. A line that runs nothing (`history`, `aspect` alone, a quote left open, a redacted secret) gets a block too, its input line and what came of it.

The screens sit on a strip, Workspaces ‹ History ‹ the pane: ← goes left and → right, stopping at the ends (← at Workspaces and → at the pane do nothing; → never opens anything). Esc closes the innermost thing first: the `?` list, a filter or search, a log opened, the run view, then History or Workspaces back to the pane; `q` is Esc everywhere but the pane. The keys row at the foot of each screen names the keys for what has them, its neighbours on the strip among them (`← workspaces · → pane` on History, `→ history` on Workspaces); a note (`12 characters copied`) goes at its right end, beside the keys, never in their place: the keys a row must keep (`← history` at an empty prompt, `Enter run` with a line typed, where ← and → move the cursor, `Enter view` and `^C stop` while a run goes, `Esc back` and `^C stop` first on every tab of the run view of a run going, the strip's neighbours on History and Workspaces, `? keys` on every row but those where `?` types a character (a line typed or recalled, Ctrl+R's search, a `/` filter), and a row's first two keys where they fit beside a short note) stay, a space apart from it (two where no colour is drawn, but before a warning, whose `! ` sets it apart, or where only one lets it show), the note fitted to what they leave: a shorter form it carries (`11 copied`, then `copied`, so a copy is always confirmed, `?` screens among them; `copied?` where only OSC 52 may have taken it, over SSH or with no clipboard tool here that took it; `run in progress`, then `running`, then `busy`; `stopping`; History's `none listed`, then `none`), the keys a row may drop dropped to show its shortest form, and nothing where even that does not fit, never a fragment of it; a note with no shorter form takes its first clause (`cannot switch`), else its first whole words (`22 characters…`), never mid-word, and is not shown at all where fewer than 6 cells of it would be. One rule on every screen: a note saying what was typed or pressed did nothing is a warning, in the warning colour (`^C again to exit`, the prompt refusing what was typed, `no command to copy`, `cannot open <id>: …`, `cannot switch: a run is going`, `nothing to copy`, `o` with no editor or `still running` while the run shown has named no file yet, a link refused or not opened), `! ` before it where no colour is drawn, fitted only to leave the keys the row never drops. A note lasts until the next key or 4 seconds. The header of History and Workspaces drops the branch first where it does not fit, then cuts the workspace from the left, never dropping it. A toggle says what it left in its own label or the title (`w cut`, `z unzoom`, `e errors only`, `All tasks · 140`), never in a note.

Keys at the prompt and in the pane (`?` on an empty prompt lists them on the whole screen: ↑/↓ and Page Up/Down scroll the list, a drag copies its text, Esc or any other key closes it, and the pane comes back where it was):

- Enter runs the one aspect command after `⬢ aspect` (an `aspect` you type first is left out), its words read as a shell reads them: quotes, backslashes and `$'…'`, and a word's leading unquoted `~` or `~/` as your home folder (`'~/x'`, `"~/x"` and `a~/b` stay as typed); `$NAME` and `${NAME}` expand from the TUI's own environment in unquoted and double-quoted text (never in single quotes or `$'…'`; `\$` keeps a `$`, and a `$` before no name stays one); no other expansion (no `~user`, no globs). What is shown and kept is the line as typed: a variable's value goes only to the run, never to the pane's input lines, its record (`aspect history info`), recall or a copy, and ↑ expands it anew when it runs again; what the run prints is redacted of it as of a secret flag's value. The variables whose values are no secret (`HOME`, `USER`, `LOGNAME`, `PWD` (the folder the command runs in), `TMPDIR`, `SHELL`, `PATH`, `LANG`, `TERM`) are kept and shown as their values, as a `~` is. The generated variables of bash whose value changes on each expansion, `RANDOM` (0 to 32767), `SRANDOM` (0 to 2^32-1), `EPOCHSECONDS` and `EPOCHREALTIME` (seconds since 1970, the latter with microseconds after a `.`, whatever the locale), expand though no environment holds them, and, as in bash, win over an environment variable of the same name. Each gets a new value every time the line runs, ↑ and Ctrl+R included, in this session or a later one, which runs it from its record, while the line shown and kept reads `$RANDOM`; the value is no secret, so the run's command line, its record and its output show the number. A word that mixes a secret variable and a generated one (`--x=$TOKEN-$RANDOM`) has each of its variables redacted in the record, the generated one's number included. `build //... --action_env=CACHEBUST=$RANDOM` busts Bazel's action cache on every run. Every other variable's value is a secret of the run, redacted from its command line, its output, what it sends the TUI live and its record, as a secret flag's is, so `--config=$CONFIG` with `CONFIG=release` redacts `release` in the run's output too, which typing `--config=release` itself does not. Every secret, a secret flag's value as much as a variable's, is redacted only where it is 4 characters or more: a shorter one is not scrubbed from what the run shows (it would match too much that is not it), though it is still kept out of the command line and the record. Live, the pane shows the run's own lines and Bazel's redacted of every secret; what the run writes past the CLI, a program it hands a value to with the output it inherits, the TUI redacts of that run's typed variables' values alone (a program it `exec()`s writes through the CLI, redacted as the run's own lines are) (each run's are its own, so a value typed in one run redacts nothing of another's), as it does not know which of the run's flags are secret. The history keeps a copy of the build's events, which the TUI shows live and reopened (the Details tab among it), redacted and scrubbed as [`history.axl`](history.axl) above says; an event that cannot be rid of a secret is left out of that copy. Every other copy (the stream a task reads, the remote BES services a build streams to, a `--build_event_binary_file` you name) is unscrubbed of the run's secrets; the CLI's flag redaction still applies. The history's compact execution log and profile are not scrubbed either. The trade-off: a path that holds a secret is rewritten in the scrubbed copy, so the Failures tab cannot open a test log under such a path. The prompt is no shell, and says so in the keys row's note, in the warning colour, the line kept to edit and nothing run: an unset variable (`TOKEN is unset`, never an empty word; for a shell's own variable that it does not export, `UID is a shell variable, not in the environment; export it first` where exporting it passes its value on (`UID`, `EUID`, `PPID`, `HOSTNAME`, zsh's `HOST`, `HOSTTYPE`, `OSTYPE`, `MACHTYPE`, `BASH`, `BASH_VERSION`), and `SECONDS is a shell variable, not in the environment` for those whose value is of no use to a later command (`PIPESTATUS`, `GROUPS`, `LINENO`, `BASHPID`, `SECONDS`, `COLUMNS`, `LINES`)); any other expansion (`${NAME:-x}`, `$(…)`, backticks, a leading `NAME=value`: `only $NAME and ${NAME} expand here`); a pipe or chaining (`|`, `>`, `<`, `;`, `&&`, `||`, a trailing `&`: `pipes and chaining need your shell`); and a shell's or a tool's command that names no task here (`cd`, `ls`, `pwd`, `git`, `bazel`, `bazelisk`, `make`, `npm`, `cat`, `echo`, `export`: `git: not an aspect task`, and for `cd` `cd: ← ← opens Workspaces`). A repository task of that name runs as the task. The home folder is the TUI's own: `$HOME`, or, with `HOME` empty, the one the user database gives; with `HOME=/` a `~` is not expanded. The TUI writes a command's path under that folder back as `~/…` (input lines, the echo, the header, History and the exit recap), so a line copied from it runs the same here or in a shell; `aspect history list` and `info` keep the whole path, and History's `/` finds a run by its whole path. A paste never runs: a backslash's line break is joined, any other becomes a space.
- ↑/↓ (Ctrl+P/N) recall the commands of the pane's blocks, newest first, a command run twice in a row once, so recall reaches exactly as far back as the pane (a line you cleared is not recalled); the line you were typing is kept as a draft, and ↓ past the newest gives it back. Recall moves nothing in the pane; with a recalled line shown the keys row reads `Enter run · ⌥↑ its run · ↑↓ older/newer`, and ⌥↑ gives the pane the keys with that command's block selected (↑ ↑ Enter runs it again; ↑ ↑ ⌥↑ Enter opens its run view).
- Ctrl+R searches that list as you type, readline's way (`(search) 'dep': deploy --env=staging`, the match lit; `(no match)` keeps the last match shown): Ctrl+R again an older match, Backspace shortens the query, Enter runs the command shown, → or Tab puts it on the line to edit (←, Home, Ctrl+A/E, ↑ and ↓ put it there and move), Esc or Ctrl+C gives your line back.
- ← on an empty prompt opens History (press it twice when the key before it emptied the line); → there does nothing. With text on the line, ←/→ move the cursor.
- ←/→, Home/End and Ctrl+A/E move the cursor; Alt+B/F, Alt+←/→ and Ctrl+←/→ a word. Ctrl+W deletes back to a space (a whole `//pkg:target` or `--flag=value`), Alt+Backspace a word, Alt+D a word forward, Ctrl+U to the start and Ctrl+K to the end.
- Ctrl+C clears the line; on an empty prompt it asks for a second within a second, which leaves, as Ctrl+D does at once (with text, Ctrl+D deletes forward). A selection is copied as the drag ends and let go at the next key, so Ctrl+C is never a copy. Esc twice clears the line. Ctrl+L redraws the screen.
- Page Up/Down scroll the pane half a screen, Ctrl+Home goes to its top and Ctrl+End to its foot; Home and End stay the line's. The wheel scrolls three lines. At its foot the pane follows what is new, and a key that changes the line goes back there; scrolled up, the keys row says `↓ newer · ^End` at its right end. On macOS (the OS, whatever the terminal) the keys rows name the Mac keyboard's keys, Fn with the arrows (`fn↑↓ scroll` for Page Up/Down, `fn←→` for Home/End), and `?` names both (`fn↑↓ (PgUp PgDn)`), with Terminal.app's Page Up and Down (`⇧fn↑↓`) on a row of their own. Over SSH (`SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY`), where the keyboard's OS is unknown, the rows name a PC's keys and `?` both (`PgUp PgDn (fn↑↓)`). Terminal.app keeps Fn+↑/↓ (Page Up/Down) for its own scrollback, and sends Shift+↑/↓ as the arrows alone; there Shift+Fn+↑/↓ reach the TUI, as do the wheel and ⌥↑ to focus the pane. iTerm2 and Ghostty send Fn+↑/↓ and Shift+↑/↓ on; Ghostty sends Shift+Fn+↑/↓ too, which the TUI reads as Page Up/Down, while iTerm2 keeps it for its scrollback. Terminal.app may also keep Home and End and send nothing for Ctrl+Home.
- A click on a block's input line opens its run view (the run going's, or an earlier one's as History opens it; one with nothing to open says why); a click on a link opens it. Under the pointer, an input line a click opens takes the hover tint, and where the terminal has pointer shapes (OSC 22) the pointer is a hand; only links are underlined. The second half of a double-click that opened a view is ignored. A drag selects and copies on release (OSC 52, and `pbcopy`, `wl-copy`, `xclip` or `xsel` on this machine but over SSH, where the note hedges: `copied (if the terminal allows OSC 52)`), a double-click selects a word and a triple-click a line.
- Alt+↑ gives the pane the keys, the newest run selected (its last line then says `Enter view`), or the one recalled on the line. There ↑/↓ (and Alt+↑/↓) move between runs, kept in view; Enter opens the one selected; Shift+↑/↓ scroll a line, Page Up/Down half a screen, Home/End the top and the foot, the foot following again; ← opens History; Ctrl+L redraws; Esc, or typing, gives the keys back to the prompt (what you typed goes on the line). The keys row reads `↑↓ runs · Enter view · Esc prompt`, a run going or not. With no run in the pane yet, Alt+↑ says `no runs yet`.
- While a run goes: Ctrl+C stops it (again: Bazel's own escalation), and a press within a second of its end never counts toward leaving; Enter opens its run view (its header and Output at least); ← opens History.

**The run view.** Its tabs: Output, Failures, Metrics, Details and Tips (below), each shown once it has something (Output always; Failures at the first failure or collected `ERROR:`, Metrics and Details once a build starts, Tips at the first tip); a run reopened that never had its run view has its Output alone. Its header is the run's glyph (the spinner while it runs; ✓, ✗ or ■ once it ended, with its age), its command, `in <folder>` when it ran somewhere other than the TUI's folder, for a run of more than one build its pair over them (`2 failed · 1 blocked`, as its line in the pane), and how long it took. A run the TUI showed opens later exactly as it ended, read back from what it sent; any other from the history's files. A run that ends while you look at it stays shown; Esc or `q` goes back to the pane, its recap there.

**History.** This workspace's runs, newest first, as `aspect history list` lists them by default: the main tasks' runs, those that started Bazel, or those of the `History` feature's `main_tasks` (which `?` names); its title says what it shows and how many runs it lists (`Main tasks · 25`, `All tasks · 140`; `newest 500` past the row cap), and an empty list says why (`No main-task runs here · f shows all 7`). ↑/↓, `j`/`k`, the wheel, Page Up/Down, `g`/`G` and Home/End move; Enter or a click opens a run (the row under the pointer takes the hover tint); `f` shows every task's runs, or the main tasks' again; `/` filters by text as you type, over every run of the listing the workspace keeps (`Main tasks · "needle" · N`; Enter keeps it, Esc clears it); `y` copies the chosen run's command. Esc and `q` clear the filter, then go back to the pane, as → and Ctrl+C do; ← opens Workspaces.

**Workspaces.** Every workspace the history keeps runs of whose root is still there (`aspect gc` removes the rest), and those you have been in this session with no runs yet (so a switch away from a fresh workspace can come back), under a row naming the columns: the one the TUI is in first, then those you left this session, the last left first, then the rest, the one used most recently first; each by its path (`~` for your home folder, cut from the left with `…` where it does not fit), its git repository and when it last ran; the one the TUI is in marked `●`, the one it started in `· started here` (`· here` where the path would keep fewer than 8 cells, then nothing). History's keys move; `f` shows only those of this workspace's repository (a clone's worktrees and plain folders in it among them, each its own workspace), `/` filters by text, `y` copies the chosen one's root; Enter or a click switches the TUI into the one chosen (not another while a run goes, whose output belongs where it runs; the one it is in switches nothing): History lists its runs (by the main tasks of the TUI's own `config.axl`, as `aspect history list --workspace` does), a command typed runs in its root, ↑ and Ctrl+R recall its pane's commands, the pane becomes its own (under a line naming it, its earlier runs, then the blocks you ran there; the workspace you left keeps its blocks, shown again when you switch back), and the headers and the prompt box's border name it in the warning colour while it is not the one the TUI started in (`(switched)` after it where the screen draws no colour, `NO_COLOR`), the border adding `· from <workspace>` for the one you left until you go back. After a switch Workspaces opens with the workspace you left chosen, so ← ← Enter from the pane goes back, as `cd -` does. → goes back to History; Esc and `q` clear the filter, then go back to the pane. What History and Workspaces show is the task history's shared library's (`private/lib/history_query.axl`), as `aspect history` shows it; the TUI only lays it out.

Leaving: Esc or `q` on the run view, whichever tab it shows, goes back where it was opened from (the pane, as you left it, or History for a run opened there), first clearing a search or filter kept, then closing a log a Failures row opened; a run going goes on, its block's live line saying how far it is, and Enter opens its run view again. Ctrl+C on the run view of the run going stops it, as a terminal's Ctrl+C would, Bazel's own escalation applying to a second and third (on another run's run view it acts as Esc); with none going it acts as Esc, but for a press within a second of a stopped run's end, which does nothing. Ctrl+D, or Ctrl+C twice on an empty prompt, leaves the TUI: it gives the screen back and prints each command you typed, its input line and its line, to your scrollback (its whole output stays in the history). A bare `aspect` exits 0, 130 on SIGINT, and 143 on SIGTERM or a hangup (a run going is asked to stop once, by the same signal, and waited for first); one opened for a command exits with that run's code once it ended (1 where it could not start).

A task declared `task(display = "terminal")` (`aspect run`, `init`, `gc`, `auth login`, ...) typed at the prompt gets the terminal: the TUI gives the screen up, runs the task with the terminal (its process group the terminal's foreground one, so your Ctrl+C reaches it alone), and takes the screen back once it ends, its block closed with its line. `aspect run … --tui` says `ignored --tui: aspect run needs the terminal` and runs plainly.

It is an internal task: it has no name to type, and takes none from a repository's tasks. It keeps no history of its own; each run it starts of a task that keeps history keeps its own record, its command line as typed. A run of a task that keeps none (`aspect history`, a repository's own task declared `keep_history = False`) is shown live as any other, its builds' failures and results included: the TUI gives each run a private folder of its own in the temp dir (`aspect-tui-*`), where it writes the run's screen size each time the terminal is resized and such a run writes its builds' event streams for the TUI to follow, and removes it once it has read the run (`aspect gc` sweeps one a crash left). It then leaves no row in History, nothing to reopen, and no `aspect history info` hint; its header says how it ended (`exit 3`, `ended by signal 9`).

**Terminals.** The TUI takes the mouse (the wheel, a drag's selection, clicks on input lines, rows, tabs, links and folds); your terminal still selects text itself with a modifier held (Fn+drag in Terminal.app, Option+drag in iTerm2, Shift+drag elsewhere; `?` says so), and `ASPECT_TUI_MOUSE=0` leaves the mouse to the terminal. The prompt draws its own cursor, on the theme's `cursor` tint, and the chosen row of a list on its `chosen` tint, each in reverse video where the theme draws no background. Under tmux, set `set -sg escape-time 10` in `~/.tmux.conf`: tmux's default wait after Esc makes Esc slow, and an Esc then a key can read as Alt+ that key. The TUI does not detect iTerm2's tmux integration (`tmux -CC`); if it misdraws there, run it in a plain iTerm2 tab or a plain tmux session.

### The run view

- **Header:** the run's glyph and command and how long it has run (from its task's start, as the closing line counts it, so no time while it is starting; the run's line in the pane and the prompt's running row count the same), then at its right end, while a build runs, Bazel's own status (`16 actions, 15 running`), or, where the bar isn't drawn (a short screen), how far the build is (`3,830 of 8,563+ actions done`, `+` while Bazel analyses); between builds, the task's phase.
- **Build panes**, while a build runs (each ended build folds to a row; in Metrics or Details, `<`/`>` picks the build the bar, Results and those tabs show):
  - a bar of the build's progress, solid: Bazel's done count `█` in the theme's progress colour, the rest of its total `░` muted (the glyphs alone tell them apart without colour), its label `3,830 of 8,563+ actions` while it runs and `8,590 actions` at its end (`53 of 60 actions` where it stopped short);
  - the actions running now, yellow past a minute and red past five, then the slowest once the build has ended;
  - Results: targets (`192 analyzed`, as Bazel's `Analyzed N targets` counts them; Metrics adds every target configured for the build), tests (`7 passed (5 cached)`, running and pending), and the actions: `N evaluated`, Bazel's own count of the actions it evaluated (`N of T evaluated` while it is short of Bazel's total: live, or where the build stopped early), then what Bazel measured, `R ran · H cache hits (P%)` (P the cache hit rate, hits ÷ (ran + hits), live of the hits seen so far), `36 ok · 1 failed`, a row for each cache kind with hits (`action cache`, `disk cache`, `remote cache`, their counts in one column), `internal`, and at the end `N evaluated only`, what Bazel evaluated but neither ran, took from a cache, nor counted internal (unchanged, blocked by a failure, or made by an identical action); while it runs, what runs and is pending (see [docs/tui-counts.md](../../../../../docs/tui-counts.md)). No part has a glyph; what went well (built, passed, ok) is green and what failed red in all three groups, where they count any. `?` explains every word.
- **Tabs**: Output (the task's whole output, colours kept, each successful action's output folded to a count; its first line the command as a shell would echo it, `~/repo $ aspect build //... --keep_going`, secrets redacted), Failures (one row per entry of the failure summary, its excerpt under it; Enter opens its log, `]`/`[` steps the rows, `}`/`{` the attempts, shards and runs), Metrics (each kind of action with what makes it up a level in: runners, the action cache's misses, internal mnemonics; targets, tests and timings, the critical path among them), Details (the folder the run ran in, then the invocation as the Aspect Web UI's Details tab lays it out, then each option the task's rc and its call's `flags =` gave Bazel, in the order Bazel applies them, with where it came from: an rc file's line and the `--config` that expanded it, typed, a `BazelTrait` field, hook or transform, a value set in `config.axl`, the task's own default, "added by the task" for its call's own flags, or "origin not known"; secrets redacted), and Tips (`s` silences one in `~/.aspect/config.json`, its `tips.silence` setting).

Keys (`?` lists those that apply now): `↑`/`↓` or `k`/`j` scroll a line (never recall), the wheel three lines, `u`/`d` and Ctrl+`u`/`d` half a page, Page Up/Down, `b` and Space a page, `g`/Home the top and `G`/End back to following (scrolling up stops following); ←/→ step through the tabs shown, stopping at the ends, Tab and Shift+Tab cycle them, or click one; Esc (or `q`) clears a search or filter kept, then closes a file or log opened from a link or a row, then goes back where the run was opened from; the keys row says which (`Esc clear search`, `Esc clear filter`, `Esc close`, `Esc back`). `y` copies the run's command. Ctrl+F or `/` searches with a regular expression (smart case unless Ctrl+T, whole words with Alt+W; Tab filters to the matches; `n`/`N` step). `e` shows every line, errors and warnings, or errors only (the title names the level shown); `w` cuts long lines rather than wrap them; Ctrl+O unfolds every fold (the title says so); `z` gives the Output the whole screen; `t` times the Output's lines, in a muted column before them: the time since the run's task started (`+1m03s`, counted as the header and the closing line count it), then the time of day (`14:02:11`), then none again (the default). A line's time is when the run received it: when the CLI's own line was written, or when a line of Bazel's console passed the console's stages, however late the task sends it to the TUI (one busy in its own code sends its lines late, each still timed as it came), so a run reopened from its record shows the times it showed live. Bazel prints an action's output only when the action ends, so its lines are timed then; a count of repeated lines is timed when it was written, and a fold's count row, which stands for several lines, and a blank line have none. Bazel's own `--show_timestamps` prefix, where set, stays part of its line. A selection's copy leaves the column out. A run read from its output files (one the TUI did not show), or one that ended, or was read back, with no timed line, has no times, which `t` says; on a run going live, `t` turns the column on for the lines to come. A click on a path peeks at the file, `o` opens it in your editor (the `console.editor` setting, `aspect settings set console.editor <name>`, or `--console:file-hyperlink-format`) and `O` picks another; a drag selects and copies, a double-click a word and a triple-click a line.

### How a run reaches the TUI

Each run is a child `aspect-cli` in a process group of its own, its stdin `/dev/null` and no controlling terminal, so a surprise prompt fails rather than competing with the TUI's keys. It reports over a pipe of its own (fd 3, close-on-exec for anything it starts), which `ASPECT_BRIDGE` names; the child heeds the variable only when it names its parent, and removes it, so nothing it starts sees it. Its internal `Bridge` feature ([private/feature/bridge.axl](private/feature/bridge.axl)) sends the console lines in the order they arrived, Bazel's progress, the build events' file, the execution log's counts, the failure summary's console ties, the tips and the results pages, and keeps each message in the run's history entry (`ui.jsonl`, private to you, its secrets redacted, cut at 64 MiB with a closing `{"t":"cut"}` line) too. Bazel reports every action to the child alone (`--build_event_publish_all_actions`, unless a BES backend or remote cache of yours would get them too). A full pipe pauses the child, never kills it; once the TUI is gone, the child stops itself as a Ctrl+C would.

The runtime pieces it is built from: `task(display = "pane" | "view" | "terminal")` (where the TUI shows a task's runs, §19 of docs/axl.md); `ctx.std.term.take(alternate = True, interrupts = False)` (a screen held on the alternate screen, keys read as keys from the start, taken again after `Screen.release()`); `Command.run_with_terminal()` (run a command with the terminal, its process group the foreground one, and come back with its `ExitStatus`); `std.process.Command.bridge(cols, rows)` and `Child.bridge()` (spawn a child `aspect-cli` with a bridge, and read its messages, one JSON object a line, with `Readable.poller()`); `ctx.std.bridge` in such a child (`send(message)`, `cli_lines()`, `redact(text)`); `Command.exec()` (give the terminal back and replace this process with the command; in a run the TUI shows, the command runs as the run's child instead, in its process group with its stdin, its output passed on as the run's own lines, and the run exits with its code).

---

## Task console presets

A task declares the `Console` preset its runs default to with `task(console_template_preset = ...)`, one name or a dict per audience (`human`, `agent`). The builtin `auth status`, `history list`, `history info`, `history open`, every `settings` subcommand, `worktree list`, `worktree path`, `worktree inspect` and `github token` declare `answer`: no header, phase or progress lines; the closing verdict and end-of-run tips only when the run doesn't pass. A line a preset leaves blank opens no Buildkite section, so a passing run opens no section and prints nothing of Aspect's but the banner, tips and INFO lines, there as on a terminal; a failing one ends on `full`'s verdict. `setup workspace-data` declares `bare`, pinned (`console_template_preset = pinned("bare")`): Bazel runs it as `--workspace_status_command` and copies its stderr into every build's log, so no `config.axl` layout or `verbose` applies to it and no near-miss warning prints there; only a `--console:template-preset` typed on its own command line changes it.

The preset a run uses is the first that applies of: `--console:template-preset` typed on the command line, the user's `task_presets` entry for the task, a `template_preset` set in a `config.axl`, the task's own, `agent` under a coding agent, else `full`. A released config's `template_preset` still lays out every task, these included; `task_presets` or `task_templates` adjust one. stdout, `--output=json` and the task history's record are never templated; a run's `output.log` keeps the lines the preset printed, as it keeps everything the run printed. See [`docs/axl.md`](../../../../../docs/axl.md) §20.

```text
$ aspect auth status
● Aspect Cloud
    Status  logged out
    ...
```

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
| `History`                | [feature/history.axl](feature/history.axl)                                 | `args.action_logs` / `args.test_logs` / `args.main_tasks` | Keeps builds' action logs and test logs (hard-linked), failed ones' by default, in the task history, with an index beside each (`actions.json`, `testlogs.json`). `main_tasks` names the tasks whose runs `aspect history list` and the TUI's History show by default (else the runs that started Bazel). |
| `WorktreePool`           | [feature/worktree_pool.axl](feature/worktree_pool.axl)                     | `args.max_slots` / `args.abandoned_grace_hours` / `args.max_idle_days` | Sizes the `aspect worktree` pool: the advisory slot limit, how long a stopped session's slot is kept before another `add` takes it back, and how long a free slot may go unused before `add` or `prune` deletes it. |
| `BuildEvents`            | [feature/build_events.axl](feature/build_events.axl)                       | Always on; `args.max_retries` / `retry_min_delay` / `retry_max_buffer_bytes` / `timeout` / `max_event_bytes` | Retries, replay buffer and upload deadline for every BES backend the CLI streams to, and the size every event of a build streamed to one is held to (a failed action's command line is cut to fit). |
| `Telemetry`              | [feature/telemetry.axl](feature/telemetry.axl)                             | `ctx.telemetry.exporters.add(...)` in config            | OTLP traces / logs / metrics export. |
| `Console`                | [feature/console.axl](feature/console.axl)                                 | `enabled = True` (default); every task, and every `ctx.bazel.build` / `ctx.bazel.test` that redirects neither stdout nor stderr | Lays out the lines Aspect prints around a task (`--console:template-preset`, `templates`, `task_presets`, `task_templates`, and the preset a task declares, `task(console_template_preset = ...)`), and processes Bazel's stderr: relative paths, collapsed similar warnings, recapped errors, folded runs of repeated lines, and tips for failures it recognizes (tip rules, `@aspect//bazel/console_tips.axl`), with a raw log of the console (Bazel's stderr, and its stdout when both go to one file) and a file per collapsed kind. `--console:bazel-view=agent` (auto-detected) shows Bazel's console as plain lines without progress; `--console:enabled=false` puts Aspect's lines back in the `full` layout and leaves stderr inherited unless another feature adds stages of its own. |
| `Tips`                   | [feature/tips.axl](feature/tips.axl)                                       | `enabled = True` (default)                              | Collects per-task tips and surfaces them on the terminal, check-runs, and PR comments. Disable or silence ids for everyone via `ctx.features[Tips]` in config, or with `aspect settings add --repo tips.silence <id>` in the repository's `.aspect/config.json`; `aspect settings add tips.silence <id>` silences one for you alone, in `~/.aspect/config.json` (`aspect settings remove tips.silence <id>` undoes it, `aspect settings show` shows every silenced id and where it is silenced: `user_config`, `repo_config`, `config_axl` or `flag`). The terminal's last tip, `tips-hint`, gives that command for the first tip the run printed; on CI, where no developer's `~/.aspect/config.json` is read, it gives the `--repo` command, to commit, and the `--tips:silence` flag instead. |

Every feature takes `--<name>:enabled[=true|false]` on every task (`ctx.features[X].enabled` in `config.axl` sets its default), and the bare `--<name>` is its short form: `aspect build //... --console=false` is `--console:enabled=false`, and `--notify` alone turns `Notify` on. Both override `config.axl`; giving both with different values is an error. A feature has no short form where the bare flag already belongs to something else: `Deployment`, whose `--deployment` picks the deployment; any feature on a task with an arg of the same name; and a feature named like a Bazel flag on the tasks that forward it to Bazel (a `Profile` feature leaves `aspect build --profile=p.json` to Bazel), or on every task for a Bazel startup option (`--quiet`). `aspect feature <name>` lists the short form beside `--<name>:enabled` and names the commands it is left to; `aspect describe 'feature <name>'` reports them as `shorthand_unavailable_on`.

`GithubStatusChecks` and `BuildkiteAnnotations` delegate per-kind rendering through [`lib/check_dispatch.axl`](lib/check_dispatch.axl) so adding a new task kind is a single dispatch-table entry rather than an N×2 update. `GithubStatusComments` aggregates *across* tasks (one PR comment per run); `GithubLintComments` posts at the diagnostic-anchor level inside the PR's Files Changed view.

### File links

On a terminal, `print()` and the CLI's own lines on stderr link the URLs they
name and the paths to files that exist, as Bazel's console is linked: a click
opens the file in your editor at the line. In Terminal.app, which shows no
such link, the URL is written beside the path, and a tip at the end of the
task says how to open one. A coding agent, a CI job and
`TERM=dumb` get plain text. What a link opens, and where that is set, is the
`Console` feature's `file_hyperlink_format`.

What a task writes with `ctx.std.io.stdout.write` or
`ctx.std.io.stderr.write` is never linked, nor is what the CLI or Bazel
writes to stdout. A child's
output merged onto the terminal (where stdout and
stderr are one) is console output: plain when first written, and linked
like the rest of the console.

To switch file links off (URLs stay links), set `none` in one of these. The
first of these that is set wins, ahead of the repository's
`.aspect/config.json` and any `config.axl`:

- `--console:file-hyperlink-format=none` on the command line;
- `ASPECT_FILE_HYPERLINK_FORMAT=none` in your environment;
- the `console.editor` setting in `~/.aspect/config.json`: `aspect settings set console.editor none`.

`aspect settings set --repo console.editor none` sets it for everyone in the repository, below each person's own.

`console.write_link_urls` says whether each link's URL is written beside it
in Terminal.app. To leave those URLs out, keeping links everywhere else
(terminals that show them, the TUI's open-in-editor), set it to `never`, the
first that is set winning: `--console:write-link-urls=never`,
`ASPECT_WRITE_LINK_URLS=never`, `aspect settings set console.write_link_urls
never`, `aspect settings set --repo console.write_link_urls never` for
everyone in the repository, then a `config.axl`'s
`ctx.features[Console].args.write_link_urls = "never"`. With no URL written
out, the tip doesn't print either.

To leave a path in a `print()` unlinked, wrap it in `unlinked` from
`@aspect//helpers.axl`. Use it for a long list of paths, where a link on
every row is noise (the built-in `Changed files:` listing does), or for a
path that is data rather than a place to open, such as a file name to type
in a hint. `print()` never links it.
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
| [lib/bazel_results.axl](lib/bazel_results.axl) | `init_data`, `process_event`, `render_check_output`, `compute_reproducer_command`, `resolve_aspect_url`, `build_summary_data`, `build_details_data`, `renderer_templates` | build, test (and as the base for the others) |
| [lib/lint_results.axl](lib/lint_results.axl) | `init_data`, `accumulate`, `render_check_output`, `compute_annotations`, `chunk_annotations` | lint |
| [lib/format_results.axl](lib/format_results.axl) | `init_data`, `render_check_output`, `format_summary_title` | format |
| [lib/gazelle_results.axl](lib/gazelle_results.axl) | `init_data`, `render_check_output`, `gazelle_summary_title` | gazelle |
| [lib/delivery_results.axl](lib/delivery_results.axl) | `init_data`, `add_result`, `render_check_output`, `delivery_summary_title` | delivery |

Each `*_results.axl` derives its `init_data()` from `bazel_results.init_data()` (so `process_event` can populate the full bazel state). The renderers own no templates: they draw the selected preset's (`lib/template_presets.axl`). `full`'s details for each kind (`lib/template_preset_full.axl`) append `SHARED_DETAILS_BODY_TEMPLATE` to the task-specific top section so the rendered details body has the same Targets / Build Metrics / Invocation / Workflows Runner / Workspace Status / Build Metadata / Options-parsed sections everywhere.
