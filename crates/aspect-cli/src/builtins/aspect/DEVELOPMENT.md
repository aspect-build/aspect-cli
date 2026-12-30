# Developing built-in tasks

This is the contributor guide for **`crates/aspect-cli/src/builtins/aspect/`** — the AXL module that ships with `aspect-cli` and provides the `build` / `test` / `lint` / `format` / `gazelle` / `delivery` tasks. If you only want to know what each task *does*, read [`README.md`](README.md) first.

This guide explains *why* the existing tasks look the way they do and how to keep new tasks consistent with them. It covers:

1. [Architecture at a glance](#architecture-at-a-glance)
2. [The per-task lifecycle](#the-per-task-lifecycle)
3. [Traits the framework exposes](#traits-the-framework-exposes)
4. [State management: patterns and rules](#state-management-patterns-and-rules) — **load-bearing for new features**
5. [BES streaming and the broadcaster race](#bes-streaming-and-the-broadcaster-race)
6. [Per-kind result libraries](#per-kind-result-libraries)
7. [Status checks and annotations](#status-checks-and-annotations)
8. [Artifact uploads](#artifact-uploads)
9. [Anatomy of a task `_impl`](#anatomy-of-a-task-_impl) — the canonical flow with annotated code
10. [How to add a new task](#how-to-add-a-new-task)
11. [How to add a new task kind (new renderer)](#how-to-add-a-new-task-kind-new-renderer)
12. [Testing](#testing)

---

## Architecture at a glance

```
                        ┌───────────────────────────────┐
   user command  ───►   │  task `_impl(ctx)`            │
                        │  e.g. build.axl, lint.axl     │
                        └─────────────┬─────────────────┘
                                      │ iterates
                                      ▼
              ┌─────────────────────────────────────────────────┐
              │ trait hook lists                                 │
              │   BazelTrait.build_start / build_event /         │
              │     build_end / output_* / task_flags            │
              │   HealthCheckTrait.health_check                  │
              │   Phases.task_update                             │
              └────────────┬─────────────────┬──────────────────┘
                           │                 │
              registered by │                 │ consumed by
                           ▼                 ▼
        ┌──────────────────────────────────────────────┐
        │ features: Workflows, ArtifactUpload,         │
        │           GithubStatusChecks,                │
        │           GithubStatusComments,              │
        │           GithubLintComments,                │
        │           BuildkiteAnnotations, …            │
        └────────────┬─────────────────────────────────┘
                     │ render via dispatch table in
                     ▼
        ┌──────────────────────────────────────────────┐
        │ private/lib/check_dispatch.axl                       │
        │   RENDERERS = {bazel, lint, format,          │
        │                gazelle, delivery}            │
        └────────────┬─────────────────────────────────┘
                     │ each entry points at
                     ▼
        ┌──────────────────────────────────────────────┐
        │ private/lib/<kind>_results.axl                       │
        │   init_data() / render_check_output()     │
        └──────────────────────────────────────────────┘
```

Tasks own the *flow* (which Bazel command runs when, what extra processing happens around it). Features own the *cross-cutting concerns* (status checks, annotations, artifact uploads, runner health). Result libraries own the *rendering*. Tasks never poke at GitHub or Buildkite directly — they fire lifecycle events and the features react.

---

## The per-task lifecycle

`Phases` (defined in [`private/lib/lifecycle.axl`](private/lib/lifecycle.axl)) has a **single** slot, **`task_update(ctx, TaskUpdate)`**, fired zero or more times during the task. The *first* and *last* updates carry extra meaning, so one hook covers the whole lifecycle:

- **First update → init.** A handler's first `task_update` is its cue to initialize: authenticate, create the GitHub check run / first BK annotation, and read `update.subject` for the rendered title. `ph.setup` (see below) emits this first update (the `🔧 Setup` phase mark) at the very start of every task, so init always lands inside the Setup phase. Each handler guards init with a private `_state["_initialized"]` flag. The built-in surfaces register through `on_first_update`, which runs their host checks (repository, PR, `buildkite-agent`) at that first update too, so a task that reports nothing, such as `aspect settings get`, sets none of them up.

- **Middle updates → progress.** Tasks emit running updates as they make progress (lint emits one per SARIF report; build/test emit on every BES event that updates the failure / test-summary state). The per-surface throttle in `private/lib/check_dispatch` collapses chatty updates.

- **Last update → terminal.** The producer's final emit carries `final = True` with a terminal `status` (`"passed"`, `"failed"`, `"warning"`, `"aborted"`). Features take that as the cue to complete the check run / finalise the annotation, and the throttle always lets `final` through. `ph.update(..., final = True)` returns a `TaskConclusion` for `_impl` to return.

Each `TaskUpdate` carries:
- `kind` — the result-library identifier (e.g. `"lint_results"`). Drives renderer dispatch.
- `status` — `"running"`, `"failing"`, `"passed"`, `"failed"`, `"warning"`, or `"aborted"`.
- `data` — kind-specific data dict (the `init_data()` accumulator, see [Results dict shape](#results-dict-shape)).
- `subject`: the task's target patterns / formatter target / etc. `ph.setup` sets it on the first emit so handlers can read it during init; a later emit may carry a refined subject (handlers latch the last non-empty value and refresh the surface title).
- `final` — `True` on the terminal emit.
- `cancelled`: `True` on a terminal `"failed"` or `"aborted"` emit of a run that was cancelled (Ctrl+C, a signal, or AXL), whose verdict reads `Cancelled`. The handle sets it, never the producer, from `ctx.cancellation.root.cancelled` as it dispatches the emit, and records that reading with the runtime through a private `@aspect`-only hook (`__builtins__.task_internals()`, held in `lifecycle.axl`'s `_TASK_INTERNALS`). The verdict and task history use the reading of the last terminal emit before the body ended (the token as the body ends, if there was none or a surface is still open, which the post-task hook then concludes with that reading), so no surface is ever concluded twice or disagrees with the verdict. Surfaces show it through `result_text.verdict_status`: GitHub's `cancelled` conclusion, GitLab's `canceled`, the ⛔ badge and title icon, the `Cancelled` summary label, and a warning-styled Buildkite annotation.

There is **no** separate `task_started` / `task_complete` hook — the first and last `task_update` carry that intent. The `subject` rides on the first update so init has what it needs without a dedicated start signal.

The order at runtime, end-to-end:

```
ph = phases.new(ctx, data)
ph.setup(subject, kind, …)                       # FIRST thing in every _impl
  └─ Phases.task_update(🔧 Setup, subject=…)      # the first update
       └─ GithubStatusChecks inits → creates the check run
       └─ BuildkiteAnnotations inits → posts the first "info" annotation
  └─ HealthCheckTrait.health_check                # Workflows env table / server health check
BazelTrait.build_start
  └─ Workflows prints `--- :bazel: Running bazel <task> [<task-name>] <targets>`
xl = bazel_exec_log.open(bazel_trait)            # after build_start, before the spawn
events = bazel.build_events.iterator(tick_ms=…)  # create handle BEFORE the spawn
ctx.bazel.build(..., build_events = [events], execution_log = xl.sinks or False)
data["sink_invocation_id"] = build.sink_invocation_id
ph.update("running", …)                          # link surfaces in the annotation
bb_root = usable_bb_clientd_root(ctx.std)        # once per task: maps log URIs to paths
for event in events:                             # `None` on a quiet tick_ms tick
    bazel_exec_log.pump(ctx, xl)                 # exec_log_event hooks, every tick
    if event != None:
        BazelTrait.build_event(ctx, event)       # ArtifactUpload records testlog paths
        if process_event(data, event, bb_root):
            ph.update("running", …)              # streamed metadata + targets
bazel_exec_log.close(ctx, xl)                    # the rest of the log; before wait()
build_status = build.wait()
for sink in bes_sinks: sink.wait()               # the CLI-streamed BES uploads
data["sink_invocation_id"] = last_sink_invocation_id(build)  # the last run Bazel made
dispatch_bazel_build_end(ctx, bazel_trait, exit_code_of(build_status))  # ArtifactUpload uploads
... task-specific work (run formatter, parse SARIF, etc.) ...
ph.update("passed" | "failed", …, final = True)  # terminal, returns the TaskConclusion
return <TaskConclusion>
```

---

## Customizing repro & fix suggestions

`Phases` has a second slot, `repro_fix_suggestion`, that lets a user `config.axl` accept, reject, or modify the `aspect …` / `bazel …` repro and fix commands tasks emit at terminal-emit time. Common uses: rewrite `aspect …` to an internal wrapper command, strip flags the user wants kept private, suppress fix suggestions deemed unsafe in their CI environment.

Built-in tasks populate `data["repro_commands"]` / `data["fix_commands"]` with `ReproFixCommand` records (defined in [`private/lib/lifecycle.axl`](private/lib/lifecycle.axl)). The framework runs every registered handler over un-hooked entries on each surface emit via `phases.dispatch`, so no downstream consumer — CLI printer, GHSC check-run body, BK annotation, GitHub PR-comment rollup — ever sees an un-hooked entry. The `_hooked` flag on each record guarantees the hook chain runs at most once per entry, so producers and surfaces can emit freely.

Hook signature:

```python
def my_hook(ctx: TaskContext, info: ReproFixInfo) -> ReproFixSuggestion:
    # info carries typed task metadata + per-suggestion fields:
    #   info.command, info.description, info.slug,
    #   info.target, info.task_kind, info.command_kind, ...
    # See private/lib/lifecycle.axl.

    return REPRO_FIX_ACCEPT                                            # keep as-is
    return REPRO_FIX_REJECT                                            # drop
    return repro_fix_replace(command = ...)                            # rewrite command
    return repro_fix_replace(description = ...)                        # retag description
    return repro_fix_replace(command = ..., description = ...)         # rewrite both
```

On `repro_fix_replace`, omitting `command` or `description` keeps the prior value, so hooks only need to set the fields they actually want to change. Scope decisions by `info.slug` (stable, kebab-case identifier per producer) rather than parsing the command string — see the catalogue in the docstring of `phases.suggest_fixes` (`_suggest_fixes` in `private/lib/lifecycle.axl`). Replace verdicts inherit the prior slug automatically; suggestion identity stays stable across rewrites.

Register from `config.axl`:

```python
load("@aspect//:traits.axl",
     "REPRO_FIX_ACCEPT",
     "REPRO_FIX_REJECT",
     "ReproFixInfo",
     "ReproFixSuggestion",
     "Phases",
     "repro_fix_replace")

# Suggestion slugs you want to drop globally.
_DROPPED = ("format-fix-vanilla-bazel", "gazelle-fix-vanilla-bazel")

def _reject_dropped_slugs(ctx: TaskContext, info: ReproFixInfo) -> ReproFixSuggestion:
    if info.slug in _DROPPED:
        return REPRO_FIX_REJECT
    return REPRO_FIX_ACCEPT

def _rewrite_aspect_for_lint(ctx: TaskContext, info: ReproFixInfo) -> ReproFixSuggestion:
    if info.task_kind != "lint":
        return REPRO_FIX_ACCEPT
    return repro_fix_replace(
        command = info.command.replace("aspect ", "mywrapper "),
    )

def config(ctx: ConfigContext):
    lifecycle = ctx.traits[Phases]
    lifecycle.repro_fix_suggestion.append(_reject_dropped_slugs)
    lifecycle.repro_fix_suggestion.append(_rewrite_aspect_for_lint)
```

Multiple handlers chain in registration order — handler N sees handler N-1's post-verdict values on `info.command` / `info.description`. A `REPRO_FIX_REJECT` short-circuits the chain for that entry.

`ReproFixInfo` (defined in [`private/lib/lifecycle.axl`](private/lib/lifecycle.axl)) carries typed common-case fields — `task_path`, `task_kind`, `task_group`, `kind`, `command_kind`, `command`, `description`, `slug`, `target`, `status`, `exit_code`, `bazel_subcommand`, `targets`, `failed_targets` — plus an open-ended `extras` dict each task stamps with kind-specific keys, and a `data` escape hatch with the full task data dict. Prefer typed fields and `extras`; `data` is unstable across releases.

---

## Traits the framework exposes

| Trait                        | Defined in                                                                | Slots                                                                                                       | Status / Purpose |
|------------------------------|---------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------|------------------|
| **`BazelTrait`**             | [bazel/trait.axl](bazel/trait.axl)                                        | `build_start`, `build_event`, `exec_log_event`, `profile_summary`, `build_end`, `build_retry`, `bazel_attempt_end`, `build_event_sinks`, `keep_action_logs`, `keep_test_logs`, `task_flags`, `rc_flags`, `flags`, `startup_flags`, `base_flags`, `injected_flag_filters`, `extra_flags`, `extra_build_flags`, `extra_test_flags`, `extra_query_flags`, `extra_info_flags`, `extra_startup_flags`, `bes_backends`, `bes_runner_backends`, `bes_results_sources`, `execution_log_sinks`, `output_stages`, `output_display`, `output_progress`, `output_intercept`, `output_start`, `output_frame`, `output_end` | ✅ Clean. Shape every Bazel invocation in the task: extra flags, BES sinks, per-event hooks, console stages, build-end cleanup. All fields are callables / hook lists / declarative config the task reads. `exec_log_event` is a hook list a task does not iterate itself (see [Execution log hooks](#execution-log-hooks)); `profile_summary` is fired through `dispatch_profile_summary` after each invocation's `wait()`, before `bazel_attempt_end`, by every spawn that opens an execution log handle; the runtime calls `output_intercept`, `output_frame` and `output_end` itself, for every `ctx.bazel.build`/`test`/`run`/`run_all` of the task (`bazel/console.axl`'s "Held lines and frames"). |
| **`HealthCheckTrait`**       | [private/lib/health_check.axl](private/lib/health_check.axl)                              | `health_check`                                                                                              | ✅ Clean. Hook lists only. |
| **`Phases`**     | [private/lib/lifecycle.axl](private/lib/lifecycle.axl)                                    | `task_update`, `status_surface_update`, `repro_fix_suggestion`                                                                       | ✅ Clean. Hook lists only. `task_update` drives status surfaces (first update inits, `final=True` concludes — see lifecycle section above). `repro_fix_suggestion` lets a user `config.axl` accept / reject / modify repro & fix command suggestions — see [Customizing repro & fix suggestions](#customizing-repro--fix-suggestions). |
| **`DeliveryTrait`**          | [delivery.axl](delivery.axl)                                              | `delivery_start`, `delivery_target`, `delivery_end`, `delivery_manifest`, `render_manifest_file`, `upload_manifest`, `create_scheduler`, `skip_policy` | ✅ Clean. Hook callables only. |
| **`DeliveryState`**          | [private/lib/delivery_state.axl](private/lib/delivery_state.axl)          | `connect`                                                                                                   | ✅ Clean. One nullable factory `(ctx, Params) -> Backend`; `None` = the deliveryd HTTP client. `redis_state.connect` ([private/lib/redis_state.axl](private/lib/redis_state.axl)) swaps in direct Redis. Re-exported with its implementations from [delivery_state.axl](delivery_state.axl). |
| **`_ArtifactsTrait`**        | [private/lib/artifacts.axl](private/lib/artifacts.axl)                                    | `append`, `list`                                                                                            | ✅ Clean. Pattern 2: a private trait of callables, reached only through the `artifacts` wrapper. See [Artifact uploads](#artifact-uploads). |
| **`TipsTrait`**              | [private/lib/tips.axl](private/lib/tips.axl)                                              | `tip_suggestion`, `rules`, `thresholds`                                                                     | ✅ Clean. A hook list, a registration list of `tip_rule(...)` values that config and features append to, like `output_stages`, and `thresholds`, a dict of per-rule threshold overrides the profile tip rules read: it registers values rather than setting a knob. Tip state lives on the private `_TipsTrait`, reached through the `tips` wrapper. |
| **`Worktrees`**              | [private/lib/worktrees_trait.axl](private/lib/worktrees_trait.axl)                        | `score_slot`                                                                                                | ✅ Clean. Hook list only. |
| **`_WorktreePoolSettings`**  | [private/lib/worktrees_trait.axl](private/lib/worktrees_trait.axl)                        | `max_slots`, `abandoned_grace_hours`, `max_idle_days`                                                       | ✅ Clean. Private settings written only by the `WorktreePool` feature from its options; the worktree tasks read it through `worktree_pool`. |
| **`_ConsoleSettings`**      | [private/lib/console_settings.axl](private/lib/console_settings.axl)                    | `recap_max`                                                                                                 | ✅ Clean. Private settings written only by the `Console` feature from `--console:recap-max`; the failure summary's callers (the console's and the TUI's) read it through `console_settings`. |
| **`_BuildEventsSettings`**  | [private/lib/build_events_settings.axl](private/lib/build_events_settings.axl)            | `max_retries`, `retry_min_delay`, `retry_max_buffer_bytes`, `timeout`, `max_event_bytes`                    | ✅ Clean. Private settings written only by the `BuildEvents` feature from its options, read through `build_events_settings` by `grpc_sink` ([bazel/build_events.axl](bazel/build_events.axl)), so every gRPC sink a task streams to carries them. |
| **`_HistorySettings`**      | [private/lib/history_settings.axl](private/lib/history_settings.axl)                      | `main_tasks`                                                                                                | ✅ Clean. Private settings written only by the `History` feature from its options, read through `history_settings.default_filter` by `aspect history list`, so the default listing follows `ctx.std.history.default_filter`'s rule. |
| **`LintTrait`**              | [lint.axl](lint.axl)                                                      | `lint_start`, `lint_report`, `lint_patch`, `lint_end` | ✅ Clean. Hook lists. The change set reaches `lint_start` as a `LintStartInfo` argument, and `lint_end` hooks return a `LintEndResult` (suggestion records, comment URLs) that the task merges into `data["lint"]`. |

> **Note:** All public traits are re-exported from [`traits.axl`](traits.axl) for user `config.axl` ergonomics (`load("@aspect//:traits.axl", ...)`). Internal modules load from the owning module directly — the facade is a user-facing convenience, not the source of truth.

A run has one instance of each trait, shared by config, features and the task: `ctx.traits[T]` works for any trait type in any of them, creating the instance with its defaults on first access. Tasks do not declare the traits they use (`task()` rejects a `traits` argument), and `T in ctx.traits` is always `True`. Each trait's definition says which tasks fire its hooks.

Features register on a trait by referencing it in the implementation closure:

```python
def _artifact_upload_impl(ctx: FeatureContext):
    bazel_trait = ctx.traits[BazelTrait]
    ...
    bazel_trait.build_event.append(_on_build_event)   # subscribe
    bazel_trait.build_end.append(_on_build_end)       # subscribe
```

---

## State management: patterns and rules

This is the **load-bearing section for contributors writing new features**. Get it wrong and you'll either reintroduce the trait-abuse pattern (rule 1 below) or fight the framework. The three patterns below cover every legitimate case; if you think your situation needs something else, push back on the situation, not the pattern set.

### Three patterns, choose one

| Pattern | When to use | Where state lives | API shape |
|---|---|---|---|
| **1. Per-feature closure** | State is private to one feature (no other feature reads it) | Local variables in `_impl(ctx)`, closed over by the hooks the feature registers | Internal — never exposed outside the feature |
| **2. Feature-owned + Callable trait** | State has a single natural owner feature; other code reads/writes via that feature's public API; within-task only | Owner feature's `_impl(ctx)` closure | Wrapper struct (`tips.append`, `artifacts.append`, …) backed by `Callable` fields on a private trait |
| **3. Library-owned + tmpdir/JSON** | No single owning feature (many participants), or cross-task aggregation needed | `<tmpdir>/<libname>/state.json` via `record` + `json.encode/decode` | Wrapper struct backed by library functions that load/mutate/save the file |

Choose by ownership and scope:

- One feature is the natural owner of the state? → **Pattern 2.**
- No single owner / every caller is a peer participant, or cross-task aggregation needed? → **Pattern 3.**
- State is purely internal to one feature and no other feature ever reads it? → **Pattern 1.**

### Pattern 1: Per-feature closure (the default)

If your feature has state that's purely private — a counter, a debouncer, a buffer no other feature reads — keep it in `_impl(ctx)`:

```python
def _impl(ctx):
    seen_targets = {}     # private to this feature
    last_emit_ms = [0]    # boxed so closures can mutate

    def _on_event(ctx, event):
        if event.label in seen_targets:
            return
        seen_targets[event.label] = True
        ...

    ctx.traits[BazelTrait].build_event.append(_on_event)

my_feature = feature(_impl)
```

Each task gets its own `_impl` invocation, so each task has its own closure-scoped state. Nothing on a trait, nothing on `ctx`, nothing on disk. The state exists for exactly the task's lifetime.

Most existing features already use this pattern for their private state — there's nothing new here. It's listed first so the contrast with Patterns 2 and 3 is clear.

### Pattern 2: Feature-owned + Callable trait

When state has a single natural owner feature *and* other features (or the task itself) need to read or write to it. Canonical examples: tips, check-run URL, artifact registry.

The owner feature holds the state in its closure. Its public API is exposed as `Callable` fields on a trait. A library file declares the trait + wrapper struct; consumers use the wrapper. The owner feature is **co-located with the trait** in the same `private/lib/<name>.axl` file so the trait stays module-private.

```python
# private/lib/tips.axl — public API, owner feature, trait declaration, all co-located.

_Tip = record(
    id = field(str),
    severity = field(str),
    body = field(str, default = ""),
)

# Trait — implementation detail. Underscore-prefixed; never exported by name.
# Defaults are null-objects: silent no-op for void returns, empty for value returns.
_TipsTrait = trait(
    append  = field(typing.Callable[[_Tip], None],   default = lambda t: None),
    collect = field(typing.Callable[[], list[_Tip]], default = lambda: []),
)

# Wrapper struct — consumer-facing API. Hides the trait machinery.
tips = struct(
    Tip     = _Tip,
    append  = lambda ctx, tip: ctx.traits[_TipsTrait].append(tip),
    collect = lambda ctx: ctx.traits[_TipsTrait].collect(),
)

# Owner feature — co-located so it can bind closures to the module-private trait.
def _impl(ctx):
    state = []

    def _append(tip):
        for existing in state:
            if existing.id == tip.id:
                return  # dedup-by-id
        state.append(tip)

    def _collect():
        return _sorted(state)

    ctx.traits[_TipsTrait].append  = _append
    ctx.traits[_TipsTrait].collect = _collect

tips_feature = feature(_impl)
```

Consumers anywhere — they never touch the trait, only the wrapper struct:

```python
load("./private/lib/tips.axl", "tips")

tips.append(ctx, tips.Tip(id = "...", severity = "suggestion", body = "..."))
for t in tips.collect(ctx):
    ...
```

Tasks load **only the wrapper** - never the owner feature (see "Rules: what tasks must not do" below):

```python
# build.axl, lint.axl, etc.
load("./private/lib/tips.axl", "tips")
load("./private/lib/artifacts.axl", "artifacts")
```

**Why this works:**

- **State is real-private.** The closure scope is language-enforced. Other features can't reach `state` directly — they go through `tips.append`/`tips.collect`, which dispatch through the trait callables. The wrapper hides everything.
- **Null-object defaults give graceful degradation for free.** When the owner feature isn't loaded (user opted out, no CI host, feature disabled), the trait callables stay at their defaults. `tips.append(ctx, t)` becomes a silent no-op; `tips.collect(ctx)` returns `[]`. Consumers don't crash, don't need `if feature_loaded:` checks, don't have error paths to maintain. The disabled state propagates through pure data flow.
- **The wrapper is the only thing tasks see.** The underscore-prefixed `_TipsTrait` never appears in any task or feature module. If the library later changes its implementation (e.g., switches to Pattern 3), no task module needs to change.
- **Tasks don't reference owner features.** Feature loading happens via a separate channel (user `.aspect/config.axl`, framework defaults, opt-in flags). The decoupling is what makes the null-object property useful end-to-end.

**Co-location is non-negotiable.** Splitting the owner feature into a separate `feature/<name>.axl` file forces you to re-export `_TipsTrait` so the separate file can bind callbacks — which leaks the trait name out into the global namespace and defeats the encapsulation. Keep the trait, the wrapper struct, AND the owner feature in `private/lib/<name>.axl`. Other code only sees the exported `<name>` struct and `<name>_feature` symbol.

### Pattern 3: Library-owned + tmpdir/JSON

When state has no single natural owner (every caller is a peer participant) or cross-task aggregation is needed. Canonical example: rate-limit observations — every HTTP-making feature contributes, no one "owns" the rate-limit budget, and the swarm aggregator reads sibling tasks' observations.

The library declares a typed `record` for its state, serializes via `json.encode`/`json.decode`, reads/writes to a path under tmpdir that's hardcoded in the library and never appears outside it:

```python
# private/lib/rate_limit.axl — `json` is an AXL global; no load needed.

_State = record(
    observations = field(list, default = []),
    watermark = field(dict, default = {"app": None, "env": None}),
    # ...
)

# Library-owned path. Hardcoded here; never appears in any task or feature module.
_FILE = "rate_limit/state.json"

def _tmpdir(ctx):
    return ctx.std.env.var("ASPECT_WORKFLOWS_RUNNER_JOB_TMPDIR") or ctx.std.env.temp_dir()

def _load(ctx):
    path = _tmpdir(ctx) + "/" + _FILE
    if not ctx.std.fs.exists(path):
        return _State()
    return _State(**json.decode(ctx.std.fs.read(path)))

def _save(ctx, state):
    path = _tmpdir(ctx) + "/" + _FILE
    ctx.std.fs.create_dir_all(path.rsplit("/", 1)[0])
    # AXL evaluator is single-threaded per task — no races between hooks
    # within one task. If load-modify-save becomes a profile hotspot, the
    # natural next move is an in-memory cache backed by rusqlite/Turso
    # keyed by task identity. For now, plain JSON load-modify-save is the
    # cheap, correct answer.
    ctx.std.fs.write(path, json.encode(state))

def _record(ctx, bucket, headers):
    s = _load(ctx)
    s.observations.append({"bucket": bucket, "ts": ..., "remaining": ..., ...})
    _save(ctx, s)

# Public API — wrapper functions take ctx, hide tmpdir/json/_State.
rate_limit = struct(
    record          = _record,
    should_throttle = lambda ctx, bucket, **kw: _should_throttle(ctx, bucket, **kw),
    usage_footer    = lambda ctx, host: _usage_footer(ctx, host),
)
```

**Why this works:**

- **No trait at all.** The encapsulation is purely the library-owned path. Underscore-prefixed `_FILE`, `_load`, `_save`, `_State` are module-private.
- **Cross-task IPC falls out for free.** Sibling readers open sibling task tmpdirs by path convention (each task writes to its own tmpdir; aggregators read multiple tmpdirs). No locking — single-writer per file.
- **Single-threaded AXL evaluator** → no concurrent writes within a task, no races, no locking primitives needed.
- **The `record` type drives ser/de.** No hand-rolled format, no parse-tolerance code. `json.encode(state)` and `_State(**json.decode(...))` round-trip cleanly.

### Rules: what features must NOT do

1. **No data fields on traits.** Trait fields are exclusively contract surfaces: `Callable` (single function - event handler, method, transform, predicate), `list[Callable]` (hook lists), or declarative config the task reads at dispatch time. **A `str`, `dict`, `list`, or any non-callable data type on a trait is the abuse pattern** and is forbidden in new code. If you need to share data across features, use Pattern 2 or 3, never a data field on a trait.

2. **No reaching into other features' state.** Features are anonymous to each other. Feature A never imports feature B and calls into its closures, accesses its variables, or reads its private state. Cross-feature data flows ONLY through:
   - **Hook signatures** — events the task fires through trait hook lists (see [The per-task lifecycle](#the-per-task-lifecycle))
   - **Pattern-2 wrappers** — `tips.append(ctx, ...)`, `artifacts.append(ctx, ...)`, etc.
   - **Pattern-3 wrappers** — `rate_limit.record(ctx, ...)`, etc.

3. **No new shared-state primitives.** Don't add a Bag, an accumulator type, a `ctx.std.kv`, a `ctx.std.db`, a per-task slot for arbitrary feature data, or any other ambient surface that lets two features pass data to each other without going through the patterns above. Every such proposal in framework history has been rejected because it relocates the abuse pattern under a different name. The three patterns above are sufficient.

4. **No user-facing configuration on traits.** Knobs the user sets in `.aspect/config.axl` (templates, formatters, severity overrides, behavior flags) belong on the feature's `args` surface, or, for a knob several features must agree on, the owning task's `args` (e.g. `aspect lint --findings-destination`), not as trait fields. A trait field that exists for users to write to in their config is the same abuse pattern as data sharing between features. When tasks need a setting a feature owns, the feature writes it to a private trait that they, or a helper they call, read: `WorktreePool` writes `_WorktreePoolSettings` for the worktree tasks, and `BuildEvents` writes `_BuildEventsSettings` for `grpc_sink`.

5. **Don't bypass the wrappers.** Even when a trait or library is reachable, callers should always go through `lib.method(ctx, ...)`. Writing `ctx.traits[X].method(...)` directly couples the caller to the trait shape, prevents the library from changing its implementation, and defeats the wrapper's encapsulation. **The trait is implementation; the struct is API.**

6. **Don't reach for in-memory shared-state shortcuts that AXL appears to support.** Module-level mutable state, "process-global" caches, ambient lookup mechanisms — even when they'd "work," they violate the patterns above and create state that survives task boundaries in ways that aren't auditable. If you find yourself wanting one, you're solving a Pattern-3 problem (cross-task aggregation) and should use tmpdir/JSON.

### Rules: what tasks must NOT do

1. **Tasks must not reference features.** A task module (`build.axl`, `test.axl`, `lint.axl`, `format.axl`, `gazelle.axl`, `delivery.axl`) defines its `_impl(ctx)`, which fires its traits' hooks. It never imports a feature name, never lists features in its `task(...)` call, never knows which features will attach to its traits at runtime. **Feature loading is a separate channel** - framework default, user `.aspect/config.axl` opt-in, etc. The decoupling is what makes graceful degradation work: a task that calls `artifacts.append` works identically whether or not the artifacts feature is loaded, because the trait callable defaults are null-objects.

2. **A task that fires a trait's hooks must iterate all of them.** Each trait's definition names the tasks that fire its hooks. Driving Bazel and then never calling `BazelTrait`'s `build_event` or `build_end` hooks means features that subscribed to those slots silently don't fire - and the failure mode is "things mysteriously don't work," not a loud error. The [canonical anatomy](#anatomy-of-a-task-_impl) shows the full iteration order; follow it, and add the task to the trait's list of firing tasks.

3. **Tasks must not touch other tasks' state.** Each task instance is hermetic — its closures, its trait instance, its tmpdir are scoped to it alone. If you find yourself wanting one task to read another's state, that's [Pattern 3](#pattern-3-library-owned--tmpdirjson) (cross-task aggregation via sibling-tmpdir reads), not a direct task-to-task communication channel.

### Cheatsheet

When designing new state-bearing code, walk this list top to bottom and stop at the first match:

1. Is the state purely private to one feature? → **Pattern 1** (closure).
2. Does one feature naturally own it and others read/write? → **Pattern 2** (Callable trait + wrapper). Co-locate trait + owner feature in `private/lib/<name>.axl`.
3. Many anonymous peer participants, or cross-task aggregation needed? → **Pattern 3** (record + JSON in tmpdir).
4. None of the above fit? → You've probably misframed the problem. Most "new" cases are actually misframed events — the data should flow as a hook argument or a hook return value through a trait the task or producing feature already exposes. Re-read [The per-task lifecycle](#the-per-task-lifecycle) before reaching for a fourth pattern.

---

## BES streaming: handle-based iterator API

BES events reach AXL through a broadcaster (see [`crates/bazel/src/fanout.rs`](../../../../bazel/src/fanout.rs)). It's fire-and-forget: every `send` clones into every subscriber's mpsc channel and never blocks. The broadcaster has no opinion about back-pressure or replay — subscribers manage their own buffering.

Tasks that need to consume events do so via an explicit iterator handle:

```python
events = bazel.build_events.iterator(tick_ms = 250)
build = ctx.bazel.build(..., build_events = [events])
for event in events:
    if event == None:   # a quiet tick, not an event
        continue
    ...
```

**Pass `tick_ms`.** Without it the iterator blocks in a bare `recv()` until the next event arrives or the stream closes, and a blocked `recv()` answers nothing — not a Ctrl+C, not a CI cancel, not a heartbeat that keeps the elapsed timer moving. A task whose loop must stay responsive while BES is quiet (every task that drives a build: Bazel can spend minutes in analysis or on one slow action without emitting anything) passes `tick_ms` and gets `None` for every quiet tick, so the loop body runs on the task's own cadence. The loop still ends when the stream closes; a cancel also surfaces as a `None`, which is why the decision to leave belongs to the loop.

The handle is created *before* `ctx.bazel.build(...)` and passed in via `build_events=[...]`. The runtime subscribes the receiver inside `Build::spawn`, before it starts reading the BEP file — so the early burst (`build_started`, `target_completed`, `named_set_of_files`) is buffered for the consumer regardless of when iteration actually starts. There is no race by construction: you can't pass a handle that doesn't exist yet, and once passed it's already subscribed.

Handles are single-use; reusing one in a second `ctx.bazel.build(...)` call errors. For retries, create a fresh handle per attempt.

Optional `kinds=` filter narrows the stream at iteration time:

```python
events = bazel.build_events.iterator(
    kinds = ["action_executed", "named_set_of_files"],
)
```

A kind is named the way `type(event.payload)` reports it — the payload message
name — so one literal reads both the filter and the payload test:

```python
events = bazel.build_events.iterator(kinds = ["action_executed"])
...
if type(event.payload) == "action_executed":
    ...
```

Beware the three naming spaces BEP hands AXL for the same event, which is what
made this a trap:

| what you read | an `ActionExecuted` event reports |
| --- | --- |
| `type(event.payload)` — payload message name | `action_executed` |
| `event.kind` — `BuildEventId` variant | `action_completed` |
| the BEP `payload` oneof field name | `action` |

`kinds=` accepts all three spellings of every *payload*, so `event.kind`-shaped
filters like `"action_completed"` and `"target_completed"` keep working —
`RESULTS_KINDS` in `private/lib/bazel_results.axl` is written that way, to match
the `event.kind` switch in `process_event` (its `"aborted"` entry is the
exception: that is a payload name, because `BuildEventId` has no `aborted`
variant — Bazel attaches an `Aborted` payload to the id of whatever was
aborted). What is *not* filterable is the four `event.kind` values that name an
event carrying no payload of its own — `pattern_skipped`, `unconfigured_label`,
`configured_label` and `unknown`; naming one is an error. `EVENT_KINDS` in
[`crates/axl-runtime/src/engine/bazel/build.rs`](../../../../axl-runtime/src/engine/bazel/build.rs)
is the authoritative table and a mistyped kind lists every accepted spelling.

Note that bazel only publishes `ActionExecuted` for *successful* actions when
`--build_event_publish_all_actions` is set; without it, only failed actions
produce one, so an `action_executed` filter on a green build legitimately
yields nothing. A task that needs every action asks through `publish_all_actions(bazel_trait)`
in `private/lib/aspect_flags.axl`, `ctx.bazel.build(publish_all_actions = True)`
or `keep_action_logs = "all"` rather than the raw flag: the runtime adds the
flag, and unless the user's own flags or rc ask for it, the BES backends the
CLI streams to, its file sinks and a requested `--build_event_binary_file` get
the stream as Bazel sends it without the flag, while hooks and iterators see
every action. A `--bes_backend` or `--build_event_json_file` Bazel serves
itself is not trimmed. A feature that can do without every action when Bazel
sends the events out itself (a `--bes_backend`, or a remote cache it uploads
the events' files to, whose outage stops the stream at the first successful
action) asks through `publish_all_actions_unless_sent_out` instead.

The mpsc channel between the broadcaster and the iterator is unbounded; iterate promptly to keep memory in check, or call `events.drain()` to stop accumulating events.

**Which invocation is this?** A `bazel_trait.build_event` hook (like an `exec_log_event` hook, and for the same reason) can fire for several Bazel invocations of one task: `aspect delivery` drives Bazel three times, a retried `build` up to three. The event itself names no invocation, so read it off the task — `ctx.task.current_phase()` is `build`, `deliver`, `lint`, `populate`, `build_retry_2`, `rebuild_3` (a `run --watch` or `build --watch` rebuild), `retest_3` (a `test --watch` rerun), … Guard it rather than reaching straight for `.name`: a site that opens no phase hands a hook `None`. `ctx.task.name` names the task for a hook more than one task registered. See [Execution log hooks](#execution-log-hooks) for the full list and the one case the phase name cannot separate.

---

## Per-kind result libraries

Every task that surfaces data goes through a `private/lib/<kind>_results.axl` library that owns the rendering for that task type. The contract:

```python
def init_data():
    """Return a fresh data dict. Should derive from bazel_results.init_data()
    so process_event() can populate the full bazel state."""

def render_check_output(ctx, data, status, render_ctx, links,
                        templates = None, metadata_keys = None):
    """Return {title: str, summary: str, text: str} suitable for both a GitHub
    check-run output and a Buildkite annotation body."""
```

The lint / format / gazelle / delivery libraries all start their `init_data()` from `bazel_results.init_data()` and namespace their kind-specific extensions under a sub-dict keyed by the kind name:

```python
load("./bazel_results.axl", bazel_init_data = "init_data")

def init_data():
    r = bazel_init_data()
    r["lint"] = {
        "diagnostics":    [],
        # ... other lint-specific keys ...
    }
    return r
```

…and their `details` template, in each preset (`full`'s in `template_preset_full.axl`), appends `SHARED_DETAILS_BODY_TEMPLATE` to its task-specific top section:

```python
_FORMAT_DETAILS = """{% if no_files_to_format %}
... task-specific top section ...
{% endif %}
""" + REPRO_COMMANDS_BLOCK + SHARED_DETAILS_BODY_TEMPLATE
```

Result: under `full`, every task, even gazelle and format, renders the same `### Bazel targets` / `### Bazel details` body sections at the bottom. Adding a sub-block under `### Bazel details` in `SHARED_DETAILS_BODY_TEMPLATE` automatically appears across every task type with no per-kind change.

### Results dict shape

The dict returned by `init_data()` is a two-tier structure: **task-managed scalars at the root**, **BES-derived bazel state under `["bazel"]`**. The split mirrors the rendered output — everything below `### Bazel details` reads from `data["bazel"][...]`, while task-driven scalars (start/finish time, target pattern, sink invocation id, reproducer command) stay at the root for code that doesn't run bazel.

```
data = {
  ┌─ Task-managed (root) ──────────────────────────────────────────────┐
  │ "start_time_ms":             0,    # task wall start (epoch ms)    │
  │ "finish_time_ms":            0,    # task wall end (epoch ms)      │
  │ "target_pattern":            "",   # joined args.targets           │
  │ "sink_invocation_id":        "",   # gRPC BES sink UUID (final)    │
  │ "repro_commands":            [],   # producer-authored entries:   │
  │ "fix_commands":              [],   #   {"command", "description"} │
  │ "bazel_attempts":            [],   # per-attempt history when      │
  │                                    # bazel retried (else empty);   │
  │                                    # each entry has {attempt,      │
  │                                    # exit_code, sink_invocation_id,│
  │                                    # bazel: <full bazel sub-dict>} │
  │ "bazel_exit_code":           0,    # Bazel client's exit code once │
  │                                    # it exited; names a failed     │
  │                                    # run's cause                   │
  │                                    # (`_EXIT_CODE_LABELS`)         │
  │ "console_failures":          None, # the console's failures        │
  │                                    # (`last_build_failures`), set  │
  │                                    # as the task concludes; the    │
  │                                    # surfaces' failure lists       │
  └────────────────────────────────────────────────────────────────────┘

  ┌─ Bazel state (BES-derived) ────────────────────────────────────────┐
  │ "bazel": {                                                         │
  │   # Failures                                                       │
  │   "failed_targets":          [...],   "failed_actions":      [...] │
  │   "failed_actions_total":    0,       "failed_action_labels": [...]│
  │                                                                    │
  │   # Tests                                                          │
  │   "failed_tests":            [...],   "flaky_tests":          [...]│
  │   "passed_tests":            [...],   "test_details":          {}  │
  │   "passed_test_total":       0,       "failed_test_total":      0  │
  │   "flaky_test_total":        0,       "cached_test_total":      0  │
  │   "executed_test_total":     0,                                    │
  │   "executed_duration_ms":    0,       "cached_duration_ms":     0  │
  │                                                                    │
  │   # Targets                                                        │
  │   "target_kinds":            {},      "built_targets":        [...]│
  │   "targets_total":           0,                                    │
  │   "targets_configured":      0,                                    │
  │   "targets_configured_not_including_aspects": 0,                   │
  │   "targets_configured_counted":               0,                   │
  │                                                                    │
  │   # Action metrics                                                 │
  │   "actions_executed":        0,       "actions_cached":         0  │
  │   "actions_total":           0,       "action_mnemonics":       {} │
  │   "runner_counts":           {},      "action_cache_stats":     {} │
  │                                                                    │
  │   # Bazel timing (BES build_metrics; distinct from task wall)      │
  │   "wall_time_ms":            0,       "cpu_time_ms":            0  │
  │   "analysis_phase_time_ms":  0,       "execution_phase_time_ms":0  │
  │   "critical_path_ms":        0,                                    │
  │   "profile":                 None,  # profile summary, to_dict()   │
  │                                                                    │
  │   # Build setup                                                    │
  │   "packages_loaded":         0,                                    │
  │   "num_analyses":            0,       "num_builds":             0  │
  │                                                                    │
  │   # Invocation identity                                            │
  │   "invocation_id":           "",      "bes_results_url":       ""  │
  │   "build_tool_version":      "",      "build_command":         ""  │
  │   "cpu_arch":                "",      "compilation_mode":      ""  │
  │   "workspace_directory":     "",      "working_directory":     ""  │
  │   "server_pid":              0,                                    │
  │                                                                    │
  │   # User-facing key-value tables                                   │
  │   "metadata":                {},   # build_metadata BES event      │
  │   "workspace_status":        {},   # workspace_status BES event    │
  │   "options_parsed":          {                                     │
  │     "explicit_cmd_line":     [],   # for the displayed command     │
  │     "startup_options":       [],                                   │
  │     "cmd_line":              [],                                   │
  │   },                                                               │
  │                                                                    │
  │   # Termination                                                    │
  │   "aborted":                 False,                                │
  │   "abort_reason":            "",      "abort_description":     "" │
  │   "stream":                  "",   # "started", "finished"         │
  │ },                                                                 │
  └────────────────────────────────────────────────────────────────────┘

  ┌─ Per-kind extensions (added by private/lib/<kind>_results.init_data) ───┐
  │ # lint     → data["lint"]                                          │
  │   "diagnostics", "strategy", "strategies", "build_failed",         │
  │   "linter_exit_code",                                              │
  │   "changed_files", "tools_run",                                    │
  │   "counts_by_severity", "counts_by_tool"                           │
  │ # format   → data["format"]                                        │
  │   "scope", "formatter_target", "severity_resolved",                │
  │   "affected_files", ...                                            │
  │ # gazelle  → data["gazelle"]                                       │
  │   "gazelle_target", "check_only", "severity_resolved",             │
  │   "dirs", "affected_files", ...                                    │
  │ # delivery → data["delivery"]                                      │
  │   "prefix", "commit_sha", "build_url", "ci_host", "mode", ...      │
  └────────────────────────────────────────────────────────────────────┘
}
```

**Why the split:**

- *Bazel-derived* state only exists when bazel actually ran. Non-bazel tasks (or pre-bazel phases) leave `data["bazel"]` at its zero defaults, and the renderer skips empty sub-blocks.
- *Task-managed* scalars are populated by AXL code (e.g. `now_ms(ctx)` for `start_time_ms`), independent of any bazel invocation. They're read by code that doesn't care about bazel — the lifecycle / status surface plumbing.
- *Per-kind extensions* are namespaced under their kind sub-dict (`data["lint"][...]`, `data["format"][...]`, etc.) so the schema is self-documenting: a reader sees `data["gazelle"]["affected_files"]` and immediately knows it's gazelle's notion of affected files (vs. format's, which lives at `data["format"]["affected_files"]` — different semantics, same key).

**Reading conventions:**

- `process_event(data, event, bb_root)` writes BES events into `data["bazel"][...]`. Task code that drives bazel (`run._run_impl`, `lint._impl`, etc.) calls `process_event` for each BES event.
- Renderers (`build_summary_data`, `build_details_data`, `build_invocation_rows`, `_build_invocation_stats`, …) read primarily from `data["bazel"][...]`. The `<task>_results.axl` libraries delegate to those for the shared sections and add their own per-kind data on top.
- Status surface handlers (`feature/buildkite_annotations.axl`, `feature/github_status_checks.axl`, `feature/github_status_comments.axl`) receive the dict via `update.data` and pass it through to renderers — they don't read individual keys themselves except for severity/conclusion classification, which uses a small, well-known set of `bazel.*` counters.

**Mirrors the rendered structure:**

The Aspect Web UI exposes three tabs per invocation: *Targets / Logs / Details*. The status surface body mirrors that shape:

| UI tab | Status surface section | Data source |
|---|---|---|
| Targets | `### Bazel targets` | `data["bazel"]["passed_tests"]`, `failed_tests`, `built_targets`, `failed_actions`, … |
| (Logs) | (not on status surfaces — the CI log link covers it) | — |
| Details | `### Bazel details` (umbrella with `<details>` sub-blocks) | `data["bazel"]["options_parsed"]`, `metadata`, `workspace_status`, `action_mnemonics`, … |

Plus task-level sections at the top (primary task data, Artifacts, Task timing) and a separate `### Runner metadata` section for Aspect Workflows runner identity (`data["bazel"]` is the *invocation* it ran; the runner metadata is the *machine* — kept distinct).

---

## Status checks and annotations

[`private/lib/check_dispatch.axl`](private/lib/check_dispatch.axl) holds the parts both `GithubStatusChecks` and `BuildkiteAnnotations` would otherwise duplicate:

```python
load("./private/lib/check_dispatch.axl",
    "RENDERERS",          # kind → struct(init, render)
    "renderer_for_kind",
    "kind_for_task",      # task_kind → kind for the initial pre-update render
    "to_display_name",
    "make_render_ctx",    # build the render_ctx dict from feature state
    "apply_artifact_links",  # copy artifacts.by_kind/by_label onto links
    "should_emit_update",    # throttle non-final updates, always pass terminals
)
```

When a new task kind is added (see [below](#how-to-add-a-new-task-kind-new-renderer)), the only change to the dispatch is a single entry in `private/lib/check_dispatch.axl`'s `RENDERERS` table. Both features pick it up automatically.

### Summary header rows

The `· `-separated rows above the **Last update** line (the same data on GH check-runs, BK annotations, and GHSC summary comments) are built by `bazel_results.build_invocation_rows`. They are grouped semantically — each row answers one question, kept short enough that the row fits on a single visual line in narrow surfaces.

| Row | Question it answers      | Items                                                                                                           |
|-----|--------------------------|-----------------------------------------------------------------------------------------------------------------|
| 1   | **What & when?**         | status icon + label · `📅` ISO date · `⏱` elapsed with phase breakdown                                          |
| 2   | **Who & what tools?**    | `👤` user · `🖥` build host · `💎` aspect-cli version                                                           |
| 3   | **Where did the code come from?** | `:octocat:`/`🦊`/`🪣` repo · `🔀` PR · `⎇` branch · `✏️` commit · `🏃` trigger                                  |
| 4   | **What did bazel do?**   | `📦` targets · `⚡` actions executed/cached · `🧪` tests run/cached · `🔧` bazel cmd · `🎯` CPU · `⚙️` config   |
| 5   | **Where did it run?**    | `🚀` Workflows runner version · `☁️` cloud · `📍` AZ · `💠` instance type · `🤖` instance ID                    |
| 6   | **Project taxonomy**     | `🔗` custom links · `🏷` tags                                                                                    |
| 7   | **Where to dig deeper?** | `✨` Aspect Workflows record · `🐙`/`🏗`/`🦊`/`⭕` CI host (Actions / Buildkite / GitLab / Circle)                        |

Why the split is shaped this way:

- **Row 1 stays minimal.** Rendered on a narrow CR widget (BK left rail, GH check-run header) the first row should show outcome + duration with no horizontal pressure. The phase breakdown after `⏱` already adds 4–8 short tokens, so adding user/host/CLI on top wraps into multiple visual lines on most surfaces.
- **Row 2 (actor & toolchain) is grouped because the items are about *the run's identity* — who started it, on what machine, with which CLI build.** Together they're the "blame & repro" axis: triaging a bad run usually wants all three at once.
- **Rows 3 (VCS) and 4 (build content) form the natural pair: where the code came from + what bazel did with it.** A reader who clicks into a run for "what was the load like?" reads row 4; "what's the change under test?" reads row 3.
- **Row 5 (Workflows runner) is gated on actually running on an Aspect Workflows runner.** Off-Workflows runs (a developer laptop, a generic CI host) skip it entirely instead of rendering five empty cells.
- **Row 6 (tags + custom links) holds project-specific taxonomy.** Workflows configs add custom links and tags that don't have a fixed semantic meaning to the renderer; collecting them into one row keeps the structured rows above unpolluted.
- **Row 7 (external links) is "click here for more."** The Aspect Web UI link and the CI host link are entry points to surfaces with deeper detail than the check-run body — keeping them at the bottom matches the read order: scan the structured data above, then jump.

Empty rows are skipped — the per-row `if row:` filter in the assembly loop keeps the rendered output tight when a row has no items (e.g. a non-Workflows run skips row 5 cleanly).

Feature-local responsibilities (which can't be lifted because the surfaces differ):

- **`GithubStatusChecks`** authenticates against GitHub via the Aspect Workflows GitHub App, fetches the running job URL via the Actions REST API, posts annotations only on the *terminal* update (GitHub appends across PATCHes — running emits would duplicate findings), and supports lint annotations + multi-batch chunking.
- **`BuildkiteAnnotations`** probes for `buildkite-agent` on PATH, builds a leading task pill (`[:aspect: task <key>]`) so a step that runs multiple tasks gets distinguishable annotations, and maps `(kind, data, status)` to `--style success/info/warning/error` via `_severity_for`.

---

## Artifact uploads

`feature/artifacts.axl` registers two callbacks on the Bazel trait:

- `_on_build_event(ctx, event)` on `bazel_trait.build_event` — records testlog paths, profile output, etc. as the BES stream goes by.
- `_on_build_end(ctx, exit_code)` on `bazel_trait.build_end` — uploads the recorded files via the host CI's artifact API (GitHub Actions REST, `buildkite-agent artifact upload`, CircleCI `store_artifacts`, GitLab Generic Packages), then publishes the resulting URLs.

For these to fire, the task **must** iterate `bazel_trait.build_event` inside its BES loop and `bazel_trait.build_end` after `build.wait()`. Skip either and no upload runs. The canonical pattern is in the [Anatomy of a task](#anatomy-of-a-task-_impl) section below.

---

## Execution log hooks

`BazelTrait.exec_log_event` is the per-entry hook for Bazel's compact execution log, the `build_event` equivalent for actions rather than targets. It is a hook list a task does **not** iterate itself: unlike `build_event`, it needs a handle created before the spawn and drained before `wait()`, so the whole lifecycle lives in [bazel/exec_log.axl](bazel/exec_log.axl) and a task calls three verbs.

```python
load("@aspect//traits.axl", "BazelTrait", "ExecLogHook")
load("@aspect//private/lib/execlog.axl", "execlog")

def config(ctx: ConfigContext):
    res = execlog.resolver()

    def _on_entry(ctx, entry):
        res.observe(entry)                       # feed the id table, every kind
        if type(entry.type) == "spawn":
            print(res.spawn_key(entry.type), len(res.inputs(entry.type)))

    ctx.traits[BazelTrait].exec_log_event.append(ExecLogHook(
        on_entry = _on_entry,
        kinds = execlog.RESOLVER_KINDS,          # see "name your kinds" below
    ))
```

**Name your kinds.** A log carries one entry per spawn *plus* one per file, directory, input set and runfiles tree: 10k-50k entries on a medium build, where only a few hundred are spawns. `ExecLogHook.kinds` becomes the `kinds` of the hooks' handle (`bazel.execution_log._hook_iterator(kinds = ...)`, `iterator`'s private twin, which beside the caller's own execution log ends without the warning a task's own iterator gets), which filters by payload tag **in Rust**, before an entry is turned into a Starlark value. `kinds = []` means every kind and should be rare. `ExecLogHook.file_paths` narrows the `file` entries the same way, to those whose path contains one of its strings (the TUI's `Bridge` asks for `/testlogs/`). When several hooks are registered the runtime is given the union, and dispatch re-checks each entry's kind in AXL only when the hooks disagree.

**A raw entry is not usable on its own.** Entries reference each other by id: a spawn says `input_set_id = 42`, and only a `file` entry carries a digest. [private/lib/execlog.axl](private/lib/execlog.axl) has the resolver that turns ids back into paths, digests, spawn keys and action-key fingerprints. Resolution needs the id-carrying kinds, so a hook that resolves must ask for `execlog.RESOLVER_KINDS`, not just `["spawn"]`.

**`entry.id` does not identify a spawn.** Bazel numbers only the entries something else refers to by id, so every `spawn` arrives with `id = 0`. Name or deduplicate one with the resolver's `spawn_key(spawn)` — its primary output path — not with the id.

**Hooks fire during the build only when the task has a drain loop to pump from.** The tasks with a `sleep_iter` tick loop (`lint`, `format`, `gazelle`, `warming`, `delivery`, `run`) call `pump` every tick. `build` and `test` pump from `bazel/invocation.axl`'s `on_event`, whose loop exists only when something created a BES event iterator — an `exec_log_event` hook does not, deliberately: a BEP file and a parsed event stream are a real cost to impose on a feature that reads no build events. With no iterator every hook fires in `close` instead, still before `wait()` and still with every entry. The contract is completeness, not timeliness. `cache diff`'s wired spawn is the one site that pumps nothing at all for that reason — it asks for no event stream, so every one of its hooks fires from `close`.

**Which invocation is this?** A task can drive Bazel more than once — `aspect delivery` does it three times (phases 1 and 3 dispatch; the phase-2 checksum re-run deliberately does not, see [`exec_log_wiring.rs`](../exec_log_wiring.rs)), `cache diff` also three (only `--mode=precise`'s pre-pass dispatches), a retry loop opens a fresh handle per attempt, and `run`, `build` and `test --watch` one per rerun — and an entry carries nothing identifying which invocation produced it. The hook's `TaskContext` does:

```python
def _on_entry(ctx, entry):
    phase = ctx.task.current_phase()
    where = phase.name if phase else ""     # "build" / "deliver" / "lint" / ...
```

A task *that opens a phase* opens it before it spawns Bazel, so the phase is set for every entry a hook receives, whether it arrived from `pump` or from `close` — hence the guard above rather than a bare `.name`, because `cache diff` opens none and hands a hook `None`. The names a hook sees today: `build` (`build`, `format`, `gazelle`, `run`, delivery phase 1), `test`, `lint`, `populate` (`ci warming`), `deliver` (delivery phase 3), `rebuild_<n>` on a `run --watch` or `build --watch` rebuild, `retest_<n>` on a `test --watch` rerun, `build_retry_<n>` / `test_retry_<n>` on an attempt after the first (`rebuild_<n>_retry_<k>` / `retest_<n>_retry_<k>` within a watch rerun) — so retries and rebuilds are distinguishable too — and nothing at all under `cache diff`. `ctx.task.name` is the other half, for a hook several tasks registered. [`tests/exec_log_event.rs`](../../../tests/exec_log_event.rs) asserts the name a hook actually read at every call site.

Two invocations under one *single* phase would not be distinguishable, and `sink_invocation_id` cannot substitute — it is `None` unless a gRPC BES sink exists. No built-in task is shaped that way today, and closing the gap is additive: a per-invocation identifier would be a new accessor, not a changed `on_entry` signature.

**`spawn.metrics` is thinner than it looks.** `input_files` and `input_bytes` are documented in `spawn.proto` as "0 if unavailable", and unavailable in practice means *locally executed* — only the cache and remote-execution paths populate them. So on a cold build, the one where input counts are most interesting, they read 0 throughout. Count from the input-set graph instead (`len(res.inputs(spawn))`), which is why the resolver exists.

**The stream is lossless.** The reader sends blocking, so every subscriber receives every entry — a hook and a decoded `file()` sink alike. That blocking earns its keep: the reader decodes a file already complete on disk and outruns any AXL loop by a wide margin, so a consumer falls more than a buffer behind within the first few hundred entries, and a producer that dropped instead would drop by a different amount every run. A handle's `kinds=` filter runs in Rust before an entry becomes a Starlark value, which on a 10k-50k-entry log is most of the work.

A sink and a handle can be combined — `execution_log = [bazel.execution_log.iterator(), bazel.execution_log.file(path = ...)]` — and both see every entry, because the decoded channel is a broadcast; so does the CLI's own spawn telemetry reader, which `ctx.telemetry.execution_log` (`--telemetry:execution-log`) attaches. A `compact_file` sink is tee'd from the raw bytes before decoding, so it costs the decoded channel nothing.

Every decoded consumer belongs before `build.wait()`, which releases each one and then joins the reader. That is what bounds a build whose log nobody drained: the producer blocks for its subscribers, so one left undrained would park the reader forever.

**A hook cannot slow Bazel down.** In production Bazel writes `--execution_log_compact_file` as a regular file and the CLI tails it, so a slow consumer parks the CLI's reader thread, not Bazel. The cost of an expensive hook is paid at the end of the build, in `close` and the `join()` inside `wait()`, never as a stalled action graph. A fully cached build logs nothing at all — Bazel does not record actions it did not run, and local action-cache hits are not logged either.

**Draining is a safe point.** `close` blocks, but through the run's cancellation state, so once the body is forced the iteration ends instead of parking in it. That matters because `close` sits immediately before `build.wait()`, the task's one other cancellation-aware wait: the log's end-of-stream signal is the Bazel *daemon* closing the file, which an interrupted invocation need not make happen promptly.

### URL publication API

The artifact uploader publishes URLs via the [Pattern 2](#pattern-2-feature-owned--callable-trait) wrapper API:

```python
load("./private/lib/artifacts.axl", "artifacts")

# Producers (the upload feature, format's diff-upload hook, gazelle's diff-upload hook)
# register their artifacts as they're uploaded:
artifacts.append(ctx, artifacts.Artifact(
    kind = "testlogs",
    url  = direct_download_url,
    name = "testlogs.tar.gz",
))

# Per-bazel-target test files use the `label` field:
artifacts.append(ctx, artifacts.Artifact(
    kind  = "testlog_file",
    url   = url,
    name  = filename,           # "test.log", "test.xml", ...
    label = "//foo:bar_test",
))

# format / gazelle hooks:
artifacts.append(ctx, artifacts.Artifact(
    kind = "format_diff",
    url  = uploaded_url,
    name = "format.patch",
))

# Consumers (check renderer, format/gazelle for their own data) query the derived views:
artifacts.list(ctx)                          # → list[Artifact]
artifacts.by_kind(ctx)                       # → {kind: url}, non-label entries
artifacts.by_label(ctx)                      # → {label: {filename: url}}, per-target entries
artifacts.browse_url(ctx)                    # → env-derived CI artifacts page URL (no setter — derived live)
```

The owner feature is `artifacts_upload`, co-located in `private/lib/artifacts.axl`. When the upload feature isn't loaded, the trait defaults make every `artifacts.append(...)` a silent no-op and every read return empty - the format/gazelle hooks call `append` unconditionally and Just Work whether or not the feature is active.

`artifacts.browse_url(ctx)` is **not** a stored value — it's a thin re-export of `detect_artifacts_browse_url(ctx)` from `private/lib/ci.axl`, which reconstructs the URL from CI host env vars (the GH Actions run page, the BK build's canvas tab, etc.) on every call. The render-time decision "should I surface this link?" belongs to the consumer: typically gated by `if artifacts.list(ctx):`.


The check-run / annotation features consume artifact URLs via the wrapper's derived views (`by_kind`, `by_label`) routed through `apply_artifact_links` in `private/lib/check_dispatch.axl`. The renderers suppress the Artifacts row when both views are empty, so a task that didn't upload anything stays clean.

---

## Anatomy of a task `_impl`

The flow of a task that drives one Bazel invocation itself, condensed from [`warming.axl`](warming.axl). `build`, `test` and `run` get steps 3-6 from the `bazel_invocation.build(ctx)` handle ([bazel/invocation.axl](bazel/invocation.axl)) instead; `delivery.axl` repeats them once per phase.

```python
load("@aspect//bazel/build_events.axl", "announce_bes_sinks", "bes_link_data", "collect_bes_sinks", "last_sink_invocation_id", "summarize_bes_upload")
load("@aspect//bazel.axl", "BazelTrait", "bazel_announce", "bazel_exec_log", "bazel_rc", "dispatch_bazel_attempt_end", "dispatch_bazel_build_end", "exit_code_of")
load("./private/lib/bazel_results.axl", "BES_DRAIN_TICK_MS", "now_ms", "process_event", "usable_bb_clientd_root")
load("./private/lib/lifecycle.axl", "phases")
load("./private/lib/<kind>_results.axl", "conclusion", "init_data")

def _impl(ctx: TaskContext) -> int | TaskConclusion:
    bazel_trait = ctx.traits[BazelTrait]
    data = init_data()
    ph = phases.new(ctx, data)  # the lifecycle handle; holds ctx and data
    data["start_time_ms"] = now_ms(ctx)
    data["target_pattern"] = " ".join(ctx.args.targets)

    # 1. Setup, first: the `🔧 Setup` phase mark (the first `Phases.task_update`,
    #    which inits every status surface), then the parsed .bazelrc (set with
    #    `ctx.bazel.use_rc`), then the `HealthCheckTrait` hooks. A failed health
    #    check concludes the surface and ends the task inside `setup`.
    rc = ph.setup(data["target_pattern"], "<kind>_results", "build")
    announce_version, announce_command = bazel_announce.resolve(ctx)

    # 2. BES: the task's own iterator plus the sinks the CLI streams to. Both
    #    subscribe before the spawn. The gRPC sinks carry the `BuildEvents`
    #    options, the event size limit among them. `tick_ms` makes the
    #    iterator yield `None` when Bazel is quiet, so the drain loop still
    #    answers signals.
    bes_sinks = collect_bes_sinks(ctx, bazel_trait, rc)
    data.update(bes_link_data(bazel_trait, rc, bes_sinks))
    events = bazel.build_events.iterator(tick_ms = BES_DRAIN_TICK_MS)

    # 3. `build_start` hooks before the spawn (the `Workflows` feature prints
    #    its BK section marker), then the phase line and the sink announcements.
    for hook in bazel_trait.build_start:
        hook(ctx)
    ph.update("running", "Building", kind = "<kind>_results",
              phase = phases.Phase(name = "build", description = "Build targets", emoji = "🔨"))
    announce_bes_sinks(ctx, bes_sinks)

    # 4. The execution log, opened after `build_start` (which can register an
    #    `exec_log_event` hook) and before the spawn. See Execution log hooks.
    xl = bazel_exec_log.open(bazel_trait)
    build = ctx.bazel.build(
        flags = bazel_rc.hook_flags(ctx, rc, "build"),
        build_events = [events] + bes_sinks,
        execution_log = xl.sinks or False,
        announce_version = announce_version,
        announce_command = announce_command,
        *ctx.args.targets
    )

    # 5. Minted by the spawn: the "Aspect Workflows" link surfaces now.
    data["sink_invocation_id"] = build.sink_invocation_id
    ph.update("running", phases.ProgressStyles(body = "Building..."), kind = "<kind>_results")

    # 6. Drain. Pump the execution log on every tick, a quiet BES stream says
    #    nothing about it; run the `build_event` hooks (ArtifactUpload records
    #    testlogs) and `process_event` per event. Real tasks also throttle the
    #    surface emits (`MIN_HEARTBEAT_INTERVAL_MS`).
    bb_root = usable_bb_clientd_root(ctx.std)
    for event in events:
        bazel_exec_log.pump(ctx, xl)
        if event == None:
            continue
        for handler in bazel_trait.build_event:
            handler(ctx, event)
        if process_event(data, event, bb_root, std = ctx.std):
            ph.update("running", phases.ProgressStyles(), kind = "<kind>_results")

    # 7. Close the log before `wait()` (which joins its producer), then the
    #    end hooks. `exit_code_of` because a signal leaves `code` None.
    bazel_exec_log.close(ctx, xl)
    build_status = build.wait()
    for sink in bes_sinks:
        sink.wait()
    summarize_bes_upload(ctx, bes_sinks)

    # The result is on the last run Bazel made of the build: it runs it again
    # in the same invocation when a remote cache eviction failed it.
    data["sink_invocation_id"] = last_sink_invocation_id(build)
    exit_code = exit_code_of(build_status)
    dispatch_bazel_attempt_end(ctx, bazel_trait, exit_code)
    dispatch_bazel_build_end(ctx, bazel_trait, exit_code)  # ArtifactUpload uploads

    # 8. ... task-specific work (run the formatter, parse SARIF, ...).

    # 9. The terminal update returns the `TaskConclusion` `_impl` returns.
    #    A task that ends without one has its surfaces closed by `ph`.
    status = "passed" if exit_code == 0 else "failed"
    data["finish_time_ms"] = now_ms(ctx)
    bookend = conclusion(status, data)
    return ph.update(status, phases.ProgressStyles(body = bookend), kind = "<kind>_results",
                     final = True, conclusion = bookend, exit_code = exit_code)
```

`lint.axl`, `format.axl` and `gazelle.axl` follow the same steps around their own post-build work.

---

## How to add a new task

1. Create `crates/aspect-cli/src/builtins/aspect/<task_name>.axl` and follow the [canonical flow](#anatomy-of-a-task-_impl).
2. **Fire the trait hooks.** Tasks do not declare traits: `ctx.traits[T]` works for any trait. If your task drives Bazel, iterate `BazelTrait`'s hooks. If it surfaces data in CI, drive a `phases.new` handle (which fires `Phases`); its `setup` runs the `HealthCheckTrait` hooks. Artifact uploads and tips go through the `artifacts` and `tips` wrappers. Add the task to the definition comment of each trait whose hooks it fires.
3. **Do NOT list features** in the task constructor. Feature loading happens through a separate channel (framework default, user `.aspect/config.axl`). See [Rules: what tasks must not do](#rules-what-tasks-must-not-do).
4. Decide the `TaskUpdate.kind`. If your task's data shape matches an existing renderer (build/test → `bazel_results`, lint → `lint_results`, etc.), reuse it. Otherwise add a new kind: see [How to add a new task kind](#how-to-add-a-new-task-kind-new-renderer).
5. Wire the task in `MODULE.aspect`'s task registry.
6. Add a row to [`README.md`](README.md).

You get GHSC + BK annotations + artifact uploads for free as long as you (a) iterate the trait hooks listed in the canonical flow, (b) emit the right `TaskUpdate.kind`, and (c) capture `sink_invocation_id` after `ctx.bazel.build(...)`. When the feature owning a particular wrapper isn't loaded, calls through that wrapper become silent no-ops — your task code doesn't need to know.

### If your new task needs to publish or consume cross-feature data

Read [State management: patterns and rules](#state-management-patterns-and-rules) before designing the data flow. The short version:

- Private to your task body? Just a local variable in `_impl(ctx)` (Pattern 1).
- One feature naturally owns it and others consume? Pattern 2 (Callable trait + wrapper, co-located in `private/lib/<name>.axl`).
- Many anonymous peer producers or cross-task aggregation? Pattern 3 (record + JSON in tmpdir).
- Adding a data field to a trait? Stop — that's the forbidden abuse pattern.

---

## How to add a new task kind (new renderer)

If your task's data shape doesn't fit any existing kind:

1. Create `private/lib/<kind>_results.axl` exporting:
   ```python
   def init_data():
       r = bazel_init_data()
       r["<kind>"] = {...task-specific fields...}
       return r

   def render_check_output(ctx, data, status, render_ctx, links,
                           templates = None, metadata_keys = None):
       return {"title": ..., "summary": ..., "text": ...}
   ```
2. Give every preset a `details` for the new renderer, under its key: `full`'s in `private/lib/template_preset_full.axl` (ending in `REPRO_COMMANDS_BLOCK + SHARED_DETAILS_BODY_TEMPLATE`, so the rendered body has the same Targets / Build Metrics / Invocation / etc. tail as every other task) and `default`'s in `template_preset_default.axl`. The registry fails at load while a preset lacks one. The renderer draws them through `bazel_results.renderer_templates(templates, "<kind>_results")`.
3. In `private/lib/check_dispatch.axl`, add an entry to `RENDERERS` and (if your task name should resolve to this kind for the *initial* pre-update render) to `_TASK_KIND_DEFAULTS`.
4. Add a snapshot test at `private/lib/<kind>_results_test.axl` mirroring the existing ones.
5. Register the snapshot test as a task in `.aspect/config.axl` so `aspect dev test-<kind>-template-snapshots` runs it.

Both `GithubStatusChecks` and `BuildkiteAnnotations` will dispatch to your new renderer automatically — no per-feature changes.

---

## The Aspect terminal UI

The TUI is the internal task `__tui` ([private/task/tui.axl](private/task/tui.axl)); `main.rs` runs it for a bare `aspect`, and for `aspect <task> … --tui` with that command. The app is under [private/tui/](private/tui):

| Module | What it holds |
|---|---|
| `app.axl` | The loop, exit codes, the pane's keys, leaving (the recap to the scrollback), a task that needs the terminal run with it (`_hand_over`) |
| `pane.axl` | The main pane: its blocks (a command's input line, a small task's output, a recap for a run with its run view), scrolling, selection, the exit recap |
| `prompt.axl`, `line_edit.axl` | The prompt under the pane: editing, recall and search of earlier commands, the disabled prompt while a run goes |
| `earlier_runs.axl` | The pane's first blocks: what the workspace ran before |
| `runs_list.axl` | The runs list (History), and a run read back from the history's files (`past_run`) |
| `workspaces.axl` | The Workspaces screen: every workspace the history keeps runs of, and switching into one |
| `child.axl` | A run as a child `aspect-cli`: spawning it with a bridge, its messages (`take_message`), how it ended (`finish_run`), a run read back from its `ui.jsonl` (`replay_run`) |
| `runs.axl` | The state: the UI's keys and a run's, a build's start and end |
| `render.axl`, `keys.axl`, `run_view.axl`, `log.axl`, `actions.axl`, `pointer.axl` | The run view: frames, keys, tabs (Output among them), Actions rows, mouse and links |
| `testing.axl` | Helpers the TUI's test suites share |

Every run the TUI shows is a child. The child reports over a pipe of its own (fd 3), named by `ASPECT_BRIDGE`; `ctx.std.bridge` is set only in such a child, and the internal `Bridge` feature ([private/feature/bridge.axl](private/feature/bridge.axl)) sends one JSON object a line through `bridge.send`, which also keeps it in the run's `ui.jsonl`; the runtime stamps each with when it was sent (`ms` since the child took its bridge, and on the first, the `task` and the `exit`, `epoch_ms`, the wall clock then; the `exit` of a run that handed over to a program with `exec()` is timed when the program ended), and its lines carry when each ended (`times`, runs of `[ms, count]`), which time the builds and the Output's lines. Its docstring lists the messages. A run reopened from the list goes through the same `take_message` and `finish_run` as it did live, so a field added to the run view comes from a message, never from the TUI's own process.

Tests: `aspect dev test-tui` (the run view, golden frames in `crates/aspect-cli/tests/testdata/tui`), `test-tui-actions`, `test-tui-runs` (the runs list, the bridge's messages, a run read back equal to it live), `test-tui-prompt`, `test-theme-marks` (a theme's marks at every line of the TUI and the failure summary that marks a verdict, under a theme the suite pins), `test-theme-marks-agent` (the built-in marks under the `agent` layout, whatever the theme); and `cargo test -p aspect-cli --test tui` on a pseudo-terminal.

## Testing

Three layers, listed in increasing fidelity:

### Snapshot tests (per-kind result libraries)

Each `private/lib/<kind>_results_test.axl` enumerates representative scenarios (clean / partial / full failure / aborted / large-trim / etc.) and prints the rendered output. Run with:

```sh
./target/debug/aspect-cli dev test-template-snapshots          # bazel_results
./target/debug/aspect-cli dev test-lint-template-snapshots
./target/debug/aspect-cli dev test-format-template-snapshots
./target/debug/aspect-cli dev test-gazelle-template-snapshots
./target/debug/aspect-cli dev test-delivery-template-snapshots
./target/debug/aspect-cli dev test-bk-annotation-snapshots     # BK pill + body
./target/debug/aspect-cli dev test-pr-comment-snapshots        # github_status_comments aggregated PR comment
```

These run end-to-end through `render_check_output` — they exercise the actual templates, so any layout regression shows up as a visible diff in the printed scenario.

### `tests axl` — AXL unit tests

`./target/debug/aspect-cli tests axl` runs all `test_case(tc, ..., "label")` calls in `.aspect/axl.axl` (~720+ cases). Add cases there for new helpers in `private/lib/*.axl`.

### Live CI

Each task is exercised live on GitHub Actions and Buildkite via the per-task pipeline definitions in [`.buildkite/pipeline.yaml`](../../../../../.buildkite/pipeline.yaml) and [`.github/workflows/ci.yaml`](../../../../../.github/workflows/ci.yaml). CircleCI and GitLab support is covered only by the `private/lib/circleci_test.axl` and `gitlab_*_test.axl` unit tests. Each task runs twice per CI host: once with `ASPECT_DEBUG=1` (the debug variant) and once without - debug prints the `DEBUG:` lines of every `debug()` call (and the detail lines a quieter preset hides), which is the fastest way to diagnose live failures.

On self-hosted CircleCI, artifact uploads use the runner API host provided by the runner's token socket. If the installation's output service serves `/output/job/<job-id>/artifacts/0/<name>`, set `ASPECT_CIRCLECI_OUTPUT_URL` to that service's origin (for example, `https://output.ci.example.test`) to include direct per-file links in Aspect reports. Without it, uploads still work but Aspect omits direct file links rather than pointing to the public CircleCI service; the artifacts-page link uses `CIRCLE_BUILD_URL`.

When a task you change works in snapshots but fails live (artifact URL malformed, BK section missing, etc.), capture the `ASPECT_DEBUG=1` step's stdout from the BK / GHA UI — every helper logs enough state to pin down the failure mode without re-running locally.

---

## Quick checklist for new contributors

When writing a new task, feature, or library, sanity-check:

**Task lifecycle / BES streaming**

- [ ] If the task iterates BES events, create the iterator handle with `bazel.build_events.iterator(tick_ms = …)` *before* calling `ctx.bazel.build(...)`, and include it in the `build_events=[...]` list. The runtime subscribes it pre-spawn; the race is closed by construction. Omitting `tick_ms` makes the drain loop block in `recv()` and stop answering signals whenever BES goes quiet.
- [ ] Capture `data["sink_invocation_id"] = build.sink_invocation_id` after `ctx.bazel.build` returns, then emit a running `task_update` so the Aspect Workflows link surfaces live. After every sink's `wait()`, set it again to `last_sink_invocation_id(build)` (`bazel/build_events.axl`): when Bazel retried the build within the invocation after a remote cache eviction, the result is on the last run's page.
- [ ] Call `ph.setup(subject, kind, ...)` on a `phases.new(ctx, data)` handle as the FIRST thing in `_impl`. It emits the Setup phase mark (the first `task_update`, which inits the status surfaces and renders their first body from `kind` + `data`), resolves Bazel flags, and runs `health_check` (a failed check concludes the surface and fails the task).
- [ ] Iterate `bazel_trait.build_start` / `build_event` / `build_end` so features fire (BK section markers, artifact upload).
- [ ] No `traits = [...]` in the `task(...)` call (`task()` rejects it); `ctx.traits[T]` works for any trait. Add the task to the definition comment of each trait whose hooks it fires.
- [ ] Every run is kept in the task history (`aspect history`) by default. Set `keep_history = False` in the `task(...)` call only for a task whose runs nobody looks back on, as the `aspect history` tasks, which only read it, do.
- [ ] Emit a terminal `task_update` with `final=True` and a terminal `status` (`"passed"` / `"failed"` / `"warning"` / `"aborted"`) on every `return` path, and return the `TaskConclusion` it hands back. There is no separate `task_complete` hook.
- [ ] If a feature subscribes to `bazel_trait.build_event`, your BES loop must call those hooks per event — otherwise `_on_build_event` callbacks never run.
- [ ] For tasks that retry the bazel invocation, create a fresh `iterator()` handle per attempt — handles are single-use. The same applies to `bazel_exec_log.open(...)`.
- [ ] Wire the execution log through `bazel_exec_log` — `open` before the spawn, `execution_log = xl.sinks or False`, `pump` in the drain loop, `close` **before** `wait()`. Do not iterate `bazel_trait.exec_log_event` by hand and do not pass `bazel_trait.execution_log_sinks` directly; `open` already carries them.

**State management** — see [State management: patterns and rules](#state-management-patterns-and-rules)

- [ ] **No data fields on traits.** Every trait field is a `Callable`, `list[Callable]`, or declarative config the task reads at dispatch time. If you wrote `attr(str, ...)` or `attr(dict, ...)` or `attr(list, ...)` on a trait, stop and pick Pattern 2 or Pattern 3 instead.
- [ ] **Task module doesn't reference features.** No `features = [...]` in the `Task(...)` constructor; no `load(".../feature/...", ...)` from a task module.
- [ ] **Cross-feature data goes through wrappers.** Callers write `tips.append(ctx, t)`, `artifacts.append(ctx, a)`, `rate_limit.record(ctx, ...)` — never `ctx.traits[X].some_method(...)` directly.
- [ ] **User-facing config goes on feature args**, not on trait fields. Templates, formatters, severity overrides, silenced-tip ids — none of these belong on a trait.
- [ ] **New libraries that need per-task state pick Pattern 2 or 3** based on whether the state has a single natural owner. Co-locate Pattern-2 owner features with their trait in `private/lib/<name>.axl`.

**Testing**

- [ ] Run the relevant snapshot suite (`./target/debug/aspect-cli dev test-<kind>-template-snapshots`) and `tests axl` before pushing.
