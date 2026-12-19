# The TUI counts

What the Aspect terminal UI's Actions and Tests rows count, and how the failure summary
picks its entries: every input, rule, timing and category, as the code has
them. The failure summary is the same in the TUI or without it.

AXL paths are under `crates/aspect-cli/src/builtins/aspect/`.

| File | What it does |
|---|---|
| `private/lib/failure_records.axl` | Takes in each build event (`collect_event`): the counts (`count_event`), the failure records (`note_event`) and the root causes (`note_blocked`); and each execution log spawn (`count_spawn`) |
| `private/tui/actions.axl` | The bar, the Actions and Tests rows, Metrics' actions: `action_split`, `action_parts`, `action_results`, `build_progress`, `evaluated_count`, `test_progress` |
| `private/lib/failures.axl` | The failure summary (`failure_summary`) and its entries (`failure_entries`, `entry_text`) |
| `private/lib/failure_ties.axl` | What of Bazel's console ties to an entry (`console_ties`) |
| `private/feature/bridge.axl` | In the child run the TUI starts, the hooks that feed them: `exec_log_event` (the counts added up there, sent as differences), `output_frame`, `output_end` |
| `private/tui/child.axl` | In the TUI, the bridge's messages and the build events it follows: `take_message`, `take_event` |
| `crates/bazel/src/console/report.rs` | `ErrorCollector`, which keeps Bazel's `ERROR:` blocks for the ties |
| `crates/bazel/src/console/mod.rs`, `crates/axl-runtime/src/engine/bazel/output.rs` | The capture's flags (`Config::bazel_flags`, `PROGRESS_RATE_FLAG`) and plain lines' status pace (`Config::pace_status`, `pace_to_user`) |
| `crates/axl-runtime/src/engine/option_origins.rs` | A build's options and where each came from, redacted and bounded, as its history folder keeps them (`OptionOrigins`, `option_origins.json`) and the bridge's `build` message carries them |
| `private/lib/option_origins.axl` | Details' reading of them (`read`) and the words for an origin (`describe`) |

## Inputs

| Source | What is read | When it arrives |
|---|---|---|
| `ActionExecuted`, failed | primary output, mnemonic (`type`), `failure_detail` (message, category, code, `spawn_exit_code`), stderr and stdout | live; Bazel publishes every failed action |
| `ActionExecuted`, succeeded | one more action seen (`actions_seen`); internal when it has no `command_line`; its stdout and stderr, when it has them | live, only with `--build_event_publish_all_actions` |
| `TargetConfigured` | configured targets, test targets (`target_kind` ending `_test rule`); Aborted: the target failed or was skipped, and its root causes (`children`) | live |
| `TargetComplete` | built or failed; root causes (`children`); a failed one with no failed action among its children: its `failure_detail` message | live |
| `Aborted` | the `reason` and `description` under `configured_label`, `unconfigured_label`, `pattern_expanded`, `target_configured`, `target_completed` and `test_summary` ids | live |
| `TestResult` | status, attempt, run and shard, `cached_locally`, `execution_info.cached_remotely`, duration, `test.log` | live, one per attempt |
| `TestSummary` | `overall_status`, `run_count`, `shard_count` | live, after a test's last attempt |
| `BuildStarted` | the command (`test` or `coverage` tests), the workspace directory | first |
| `OptionsParsed` | `cmd_line`: an execution log of the user's own (`own_execution_log`) | at the start |
| `WorkspaceConfig`, `Configuration` | the exec root and each output directory, to find a test's log | at the start |
| `progress` | its stderr's last `[n / m]` (`bep_progress`) | live; the last one at the end |
| `BuildFinished` | the exit code's name | at the end |
| `BuildMetrics` | `action_summary`: `actions_executed`, `runner_count`, `action_cache_statistics.hits`, `actions_created`; for Metrics also the misses, their reasons and `action_data` | at the end, after `BuildFinished` |
| The console's progress area (`build.output_feed()`) | the `[n / m]` status line, the `Analyzing:` line, the running actions, `3 / 9 tests` | live, every frame (about 100 ms) |
| The compact execution log (`ExecLogHook`) | each spawn's runner, `cache_hit` and first output, and, for an action named by a path, its spawns by runner (`log_runners`); the path of each file under `/testlogs/` | live, as entries come, drained to its end before the build ends |
| The collected errors (a `bazel.output.collect_errors()` stage, `build.output_collected_errors()`) | the `ErrorCollector`'s blocks (`error`, `from`, `tail`), each `ERROR:` header's `location`, `message`, `coloured`, `boilerplate` and `body`; `not_built` (Bazel's warnings that a target will not be built, with the lines that say why); `not_built_not_kept` (those past their own 4 MiB, a muted count at the summary's end); `not_kept`, `froms_not_kept`, `stdout`, `color`, `relay_cap` | once the console has ended |
| Logs on disk | a failed action's stderr and stdout (the task history's copy first, `kept_action_log`), a test's `test.log`, Bazel's raw console log (`build.output_log`) | read when an excerpt or a tie needs them |

A `bytestream://` log is looked for under the runner's bb_clientd mount, and a
test's first in the output tree, at the path its summary gives
(`local_test_logs`). `BuildMetrics`' `build_graph_metrics` is not read (see
[Known limits](#known-limits)).

### Flags that change what arrives

| Flag or setting | Effect |
|---|---|
| A run the TUI shows | The CLI adds `--build_event_publish_all_actions` for the task alone (`publish_all_actions_unless_sent_out`) |
| A run outside the TUI | The CLI adds no `--build_event_publish_all_actions` (but where `ArtifactUpload` uploads with `upload_build_logs = "all"`), so the failure summary has no successful action's output to read (`_absorb_tails`) |
| `--show_progress_rate_limit` | Your own rate, given on the command line or in an rc file (a `--config` one too, read as Bazel takes it), stays what plain lines show Bazel's status line at; the CLI appends `--show_progress_rate_limit=0.2` after it for a console it renders or hides, so the counter it reads stays fresh. The cost is in Bazel's raw log (`bazel/N/console.log` in the task's history): about 3× more counter redraws where you set 60, 1,118 → 3,213 bytes on a 12-second build |
| `--bes_backend`, or `--remote_cache` or `--remote_executor` without `--experimental_build_event_upload_strategy=local` | Bazel sends the events out itself (`bazel_sends_events_out`), so the CLI does not add the flag: as `failed` |
| Your own `--build_event_publish_all_actions` | Every action's event, whatever the above say |
| BES backends the CLI streams to, `--build_event_binary_file` | No change: the runtime keeps the extra events from them unless your own flags ask for every action |
| `--execution_log_binary_file`, `--execution_log_json_file` | Bazel writes no compact log for the TUI (`own_execution_log`; the last value counts, and an empty or false one or the `--no` form clears it): while the build runs only the evaluated lead and `─ running · pending`; at the end `runner_count` decides the kinds |
| `--nokeep_going` | Bazel stops at the first failed action or target: `[n / m]` ends short of its total (`─` on the bar), and the tests it did not get to are `skipped` |
| `--experimental_ui_max_stdouterr_bytes` | The relay cap the action ties expect (`relay_cap`; 0 and -1 included) |
| `--color=no` | The collector takes an uncoloured `ERROR:` as Bazel's, and output is compared without escapes, as Bazel relays it then |
| `--show_timestamps` | The `(hh:mm:ss) ` prefix is left out before a line is read (`bazel_line`, and the collector's own) |
| `--ui_actions_shown` | Caps the tests counted running |

## The Actions row

The Results pane shows the actions of the build `<` and `>` pick in the
Metrics and Details tabs, the newest unless one was picked (`build_view`). A past
run History reopens is replayed from the events its history kept, so
its builds, folded rows, Results and Metrics count the same way. The critical
path is Metrics' alone, not a Results row. The
bar above the panes is the build's progress alone, and the Metrics tab lists the
same parts as the Actions rows, with what makes up each (`action_lines`). Every
count is in one unit, Bazel's actions.

```
Actions  2,138 evaluated · 57 ran · 4 cache hits (7%)
         56 ok · 1 failed
         4 action cache
         1 internal · 2,076 evaluated only
```

While the build runs:

```
Actions  4,000 evaluated · 2 ran · 832 cache hits
         1 ok · 1 failed
         832 disk cache
         2 internal
         1 running · 3,073 pending
```

### Two sources, kept apart

Bazel's `[n / m]` counter is used for two things only: the progress (the bar,
running and pending) and the one evaluated count. Every kind of work comes from
what Bazel measured: `BuildMetrics`, the build events and the execution log.
Nothing is worked out from the gap between the counter and them.

What Bazel's counter counts, measured on Bazel 9.3.3 in a workspace with one
failing genrule, a chain of 20 genrules depending on it and 30 independent
genrules:

- **Actions it re-checks and finds unchanged are counted; untouched ones are
  not.** A warm `--keep_going` rerun shows `[22 / 22]`: the failed action, its
  20 blocked dependents and 1 internal. Up-to-date actions are in `[n / m]` only
  when something dirtied them (changed files, a branch switch, a new checkout)
  and Bazel checked them again (`ExecutionProgressReceiver` counts done every
  action key its graph evaluates).
- **Actions blocked by a failure are counted.** The cold run ends at `[52 / 52]`
  with 32 processes run (30 ran, 2 internal), 1 failed, and the 20 blocked
  actions never run.
- **An identical action of another target** makes the second target's action
  without running it, and it is counted.

The counter is best effort (`UiStateTracker`, `UiEventHandler`, Bazel 9.0.0):

- Its redraws are limited by `--show_progress_rate_limit`. A user's rc can set
  it high (this repository's own `common:ci` sets 60), so the CLI appends
  `--show_progress_rate_limit=0.2`, Bazel's default, after the user's flags for
  a console it renders or hides (`bazel::console::PROGRESS_RATE_FLAG`). Plain
  lines still give Bazel's status line no more often than the user's own rate
  (`Config::pace_status`, from the flags before the capture's), and a console
  shown as Bazel wrote it gets no such flag, so what a user sees does not
  change.
- The final redraw at `buildComplete` leaves out the execution progress, so the
  last `[n / m]` a build draws can fall short of its last count. In practice
  Bazel drew its final `[n / m]` in every run measured.
- The closing line's `N total actions` is a different counter
  (`actionsCompleted`): after failed tests it is lower than `[n / m]` (the `t`
  fixture ends `[52 / 52]` on 9.3.3 and says `45 total actions`). It is not
  read.

### Evaluated

The lead, `N evaluated`, is Bazel's done count (`build_progress`,
`evaluated_count`, `evaluated_text`), with Bazel's total beside it whenever the
two differ, the pair the bar reads: `8,601 of 8,613 evaluated` while the build
runs, `8,613 evaluated` once it has finished, and `7,950 of 8,613 evaluated` at
the end of one that stopped short of its total (a failure without
`--keep_going`, a cancel), which shows the actions that never ran without a row
of their own. The done count is, while the build runs, its status line's; once
it has ended, the largest count seen, of the last a `progress` event carried
(`bep_done_total`) and the last a frame read from the console, since either can
miss the last redraw. A build Bazel never counted (a BUILD file that does not
parse) has the measured kinds' sum.

While the build runs, Bazel's counter can lag the events far behind, its total
too: on 9.3.3 a fan-out of 200 genrules showed `[1 / 2]` with 100 already
reported ran, and `[117 / 202]` against 123 ran later on. So one count drives
the bar, its label, the lead and what is pending (`_reported`): the shown done
count is the larger of the counter's and the kinds reported, the shown total
at least that and what is running, and pending the rest, never below 0. The
lead has no `≥` then, and done, running and pending add up to the total the
bar's label says (`101 of 102 actions`, `1 running`; the lead `101 of 102
evaluated`). The final screen keeps the counter's last `[n / m]`.

Where the kinds Bazel measured add up to more than its count at the end (the
counter missed its tail, or a Bazel 7 or 8 runfiles middleman, see
[Known limits](#known-limits)), the lead is their sum, `≥2,140 evaluated`, with
no total, and nothing is evaluated only. The bar's label stays Bazel's count.

The lead shares the headline's row where both fit, else it has a row of its own
above it. Narrow, a pair sheds ` evaluated` before its counts go to thousands
(`8,601 of 8,613`, then `8.6k of 8.6k`); a count alone goes to thousands
(`8.5k evaluated`) and, where even that is wider than the row, alone (`8.5k`).
On a terminal too short for both it is the last part to go before failed.
Metrics' evaluated row says the same pair (`evaluated  7,950 of 8,613 actions`).

### The headline and the hit rate

The headline after the lead is `R ran · H cache hits (P%)` (`_headline`), and
once the build has ended with its `BuildMetrics`, its folded row says the same,
shedding as the headline does where it is narrow (`rate_text`), and Metrics'
evaluated row the count apart from it, `N actions · R ran · H cache hits (P%)`:

- **R** is ok and failed.
- **H** is `local + disk + remote` (`hit_count`).
- **P** is the cache hit rate, H / (R + H), to the nearest whole percent, but 1
  for any hit and 99 while anything ran, so only none says 0% and only nothing
  run says 100% (`hit_percent`): `7 ran · 10 cache hits (59%)`. `internal`,
  `other` and what was evaluated only are in neither term. While the build
  runs it is of the hits seen so far, the disk and remote caches' (`15 ran ·
  5,599 cache hits (99%)`); the action cache's hits come with `BuildMetrics`,
  and at the end it is recomputed with them.

### The parts

| Part | At the end (`final`) | While the build runs |
|---|---|---|
| `ok` | Executed actions that succeeded: the execution log's actions any spawn of which ran (`log_kinds`); without the log, the spawns of every `runner_count` runner but the caches, `internal` and `total`, capped so that `ok`, `disk` and `remote` together never pass the executed actions that are not internal | Successful actions with a command line, but those the log says a cache served |
| `failed` | Every action the events say failed (`action_failures`), a test's own `TestRunner` too | The same, with every action's events |
| `local` (`action cache`) | `action_cache_statistics.hits` (the `action cache hit` runner when there are no statistics) | Not shown: Bazel reports none |
| `disk` | The log's actions a disk cache served every spawn of; without the log, the `disk cache hit` runner | The log's |
| `remote` | The same for a remote cache (a remote executor's cached result too); without the log, every other `… cache hit` runner | The log's |
| `internal` | `runner_count`'s `internal`, less the failed actions Bazel counted there | Successful actions with no command line |
| `other` | Without the log: the executed actions that are not internal and that no runner accounts for. Rare | Not shown |
| `evaluated only` | The evaluated count less every part above | Not shown |
| `running`, `pending` | Not shown | What runs now (`running_count`, at most what is not done) and the rest of the shown total, never below 0 |

Each failed action counts once, as `failed`:

- **`internal`** gives up the failed actions Bazel counted there: with every
  action's events, as many as it has beyond the successful internal actions
  seen; without them, one for each failure but those whose `failure_detail` code
  is `ACTION_OUTPUTS_NOT_CREATED` or `ACTION_FINALIZATION_FAILURE`, which Bazel
  counts under the runner its spawn ran in (`counted_internal`).
- **With the execution log,** its kinds give up each failed action found in it
  by primary output (`_logged_kinds`; a test's by the `test.xml` beside its
  `test.log`). Without it, the failures not taken from `internal` come out of
  `ok`, then `disk`, then `remote`.

The rows are the lead and the headline, then `ok · failed` on a row, a row for
each cache kind with hits (one kind too) with its count right-aligned with the
others' (`_cache_rows`: `8,495 action cache`, `    1 disk cache`, `1,204 remote
cache`), then `internal`, `other` and `evaluated only`, as many to a row as fit,
and while the build runs, `N running · M pending` last. No part has a glyph: the
bar keys no kinds, and the words say what each count is. What went well is green
and what failed red, where they count any (`36 ok`, `1 failed`), as the Targets
row draws `built` and `failed` and the Tests row `passed` and `failed`; `0
failed` is plain, and `other` muted. Every row starts at the value's column
(the cache rows' counts aligned within it); there is no lead-in. Where the rows
are too wide, the headline sheds `(P%)`, then `cache ` (`32 ran · 8,496 hits`),
then, the last resort before a part goes, counts go to thousands; a row of parts
too wide flows a part to a row. Where that is not enough, or
there are too few rows, parts go in `_DROP_ORDER` (what counts nothing,
`internal`, `pending`, then the cache rows fold into the headline's total, then
the hits go from it, `running`, `other`, `ok` with the headline's what ran,
`evaluated only`, then the lead); `failed` never goes, and no part is cut but one
wider than a whole row. The headline goes a piece to a row only where even its
shortest form is wider than the row and nothing under the cache rows is left.

### `evaluated only`

`evaluated only` is what Bazel evaluated past every kind it measured: evaluated by Bazel but
neither run, taken from a cache, nor internal. Typically, actions it checked
again and found unchanged, actions a failure blocked, and actions an identical
action of another target made; on Bazel 7 and 8 also a few internal actions
those versions don't count as internal (see [Known limits](#known-limits)).
Nothing Bazel publishes tells them apart, so it says `evaluated only` whatever
the outcome. It is a remainder, never a count of its own: it has a count only
from `BuildMetrics`, at the end, and none while the build runs, when the
action cache's hits are not yet known.

### Live, and at the end

While the build runs, every part is what has been reported so far (`_reported`):

- **With every action's events,** each successful action with a command line is
  `ok` until the execution log says a cache served every spawn of it, so `ok`
  can drop as `disk` and `remote` rise.
- **Without every action's events,** `ok`, `disk` and `remote` are the execution
  log's kinds; a failed action's spawn counts as `ok`, and the failures come
  apart at the end.
- **With an execution log of your own,** only the lead, and what runs and is
  pending.
- **Either can lead Bazel's count, often far;** they are shown as reported,
  and the shown done count is the larger of the counter's and their sum.
- **`N running · M pending`:** running is the larger of the rows Bazel lists
  and the `N running` on its status line; the shown total is at least the
  shown done count and that, and pending is the rest of it.

A live part shown once (`running`, `pending`, `internal`) keeps its place at 0,
and a part's width only grows, while the pane grows no bigger
(`_actions_memory`), so parts don't come and go as counts move. At the end,
`BuildMetrics` replaces all of it with the split above. A build that ended
without `BuildMetrics` keeps what was reported, with no remainder.

### The bar

The bar is Bazel's progress alone (`action_bar`), solid: `█` for its done count,
in the theme's `progress` role (blue in the `aspect` and `high-contrast` themes,
light and dark; the `ansi` theme's cyan, the `colorblind` theme's teal), then
`░` in the `muted` role for the rest of its total, in proportion
(`███████████████████████████████░░ 8,591 of 8,613 actions`). The glyphs alone
tell done from not done where no colour is drawn (`NO_COLOR`, the `mono`
theme). It has no kinds; the Actions rows tell those. Its label is `3,830 of 8,563 actions` while
the build runs (`+` while Bazel analyses), and at the end `2,138 actions`, the
largest count seen, or `53 of 60 actions` where the count stopped short of
Bazel's total. Before Bazel counts, it says what Bazel is doing.

### Metrics' Actions table

The Metrics tab lists the same parts, none of a kind there is none of, each
with what makes it up a level in and every count in one column
(`action_lines`), the counts as above:

```
Actions
  evaluated               8,555 actions · 32 ran · 8,467 cache hits (99%)
  ok                      31
    darwin-sandbox        31
  failed                  1
    darwin-sandbox        1
  action cache            8,465
    misses                90
      digest mismatch     87
  disk cache              2
  internal                56
    RunfilesTree          29
    other                 1
```

- **`ok`:** its runners' spawns, a number each, `runner_count`'s at the end
  (which counts no failed spawn), the execution log's while it runs.
- **`failed`:** the failed actions' spawns by runner, from the execution log,
  each action found by the key `_logged_kinds` uses (`failed_runners`); one the
  log has no spawn of adds none.
- **`action cache`:** Bazel's action cache's misses under it, and their
  `miss_details` reasons a level more; its hits are the row's count. The row
  shows at 0 where the cache hit nothing but missed.
- **`disk`, `remote`:** one row, the cache's spawns beside the count only where
  they are another number (`from 4 spawns`); by runner where a cache has several.
- **`internal`:** `action_data`'s internal mnemonics, then, where they sum to
  less, the rest as `other`.
- **`other`:** `executed, in no runner of Bazel's counts` under it.
- **`evaluated only`:** last, at the end.

While the build runs, the evaluated row reads `3,830 of 8,563`, the bar's shown
counts.

## The Targets rows

Results says `Targets  192 analyzed`, the targets Bazel analysed for the
patterns given, as its `Analyzed N targets` line counts them: its
`TargetConfigured` events, each once. Under it, `built`, `failed` and `blocked`.
Metrics' Targets section lists `analyzed`, then, once `BuildMetrics` has come,
`configured` (every target analysed for the build, from all repositories, once
per configuration, source files included; `58,335` for `192 analyzed` is
ordinary) and `packages loaded` (`package_metrics.packages_loaded`), then
`built`, `failures` and `blocked`.

`configured` is `target_metrics.targets_configured_not_including_aspects`, the
number Bazel prints on its `Analyzed N targets (…, T targets configured)` line:
it equals `T` in every recorded fixture on 7.7.3, 8.9.0 and 9.3.3. The other
field, `targets_configured`, counts every action lookup key Bazel's analysis
evaluated (`SkyframeBuildView`'s progress receiver: configured targets, each
aspect applied, and the workspace status where Bazel evaluated it again), so it
reads one more where the workspace status was evaluated (every 7.7.3 and 8.9.0
fixture; `212` for `211 targets configured`) and more again by the aspects
(`841` for `835 targets configured` and 6 aspect applications). It stands in
only where the other is missing.

`packages loaded` is `package_metrics.packages_loaded`, Bazel's
`PackageManagerStatistics`. It equals the `P packages loaded` of Bazel's line in
every recorded fixture, but on Bazel 7 it can read one over: 7's
`PackageFunction` counts the `//external` package the `WORKSPACE` file makes as
successfully loaded, without telling the progress receiver the line reads (`94
packages loaded` against `95` on 7.7.3 with `WORKSPACE` enabled). No field in
the events carries the line's own number.

The `?` overlay says what `analyzed` and `configured` count.

## The Tests row

```
Tests    2 passed, 4 failed (2 cached) · 1 running · 3 pending
```

| Count | From |
|---|---|
| passed | `TestSummary` with `overall_status` `passed` |
| failed | `TestSummary` with `failed`, `timeout`, `failed_to_build`, `remote_failure` or `tool_halted_before_testing`; a test target whose `TargetComplete` failed in a `test` or `coverage` build (Bazel posts no summary for it); an Aborted `TestSummary` of a test with a `FAILED_TO_BUILD` result, unless counted already. A blocked test (its `TargetComplete` failed only for another target's failure) is not a failed test, whatever its summary says |
| flaky | `TestSummary` with `flaky`: passed in the end |
| skipped | An Aborted `TestSummary` with no `FAILED_TO_BUILD` result (a build without `--keep_going` stopped first); an interrupt is no verdict |
| cached | Test targets with a summary every `TestResult` of which says `cached_locally` or `cached_remotely`, at most passed + failed + flaky (`tests_cached_text`) |

A blocked test counts on the Targets row as blocked, not here. Bazel counts
it differently: its console and its `TestSummary` call it failed to build, so
`tests failed` here can be lower than the count Bazel prints by the number of
blocked tests.

A count of 0 is left out (`0 passed` before any test finished), and the row is
hidden for a build with no test targets and no results. `passed` is green and
`failed` red where they count any. A narrow pane writes the same words, failures
first, flowed onto more rows (`count_rows`: `Tests   4 failed · 2 passed`, `1
flaky · 1 skipped (2 cached)`), as its Targets row does (`Targets 1 failed · 195
built`, a part of none left out but what was analysed), the label on a row of
its own where a part is wider than the room beside it.

While a `test` or `coverage` build runs, `N running · M pending` follows
(`test_progress`):

- **running:** test targets with a `Testing //t:a …` row in Bazel's running
  list, each once, without a summary or a failed build yet; at most
  `--ui_actions_shown` (8 by default), since Bazel lists no more.
- **pending:** the tests Bazel's status line says it runs (`3 / 9 tests`, at
  least those finished and running) less those finished (passed, failed, flaky,
  skipped) and running. Not shown while Bazel analyses, nor before its status
  line gives a test total.

## The failure summary

The Console feature prints it at the end of every build's console (`_summarize`,
an `output_end` hook ahead of the tips), from a state `collect_event` filled
from the build events (`failure_summary`). Not in a run the TUI shows
(`output_display` `none`), whose Failures tab lists the same entries. Leaving
the TUI prints the exit recap: the session's commands, each with its line
(`└ ✗ exit 1 · 2 failed · 3 blocked`).

It has a `── Failures (N) ──` section when anything failed, a
`── Other errors from Bazel ──` section when Bazel wrote errors no entry claims
(on a passing build too), for a build Bazel was interrupted in a
`■ Bazel was interrupted (exit 8)` line after both, then the counts line,
with counts where the build's events reached a `BazelTrait.build_event` hook
(every built-in task's build), else naming only Bazel's raw log. A task that
keeps a history (any but one declared
`task(keep_history = False)`, seen by `ctx.std.history.entry()`,
`failures.history_id`) and ran a build ends, once, with
`INFO: Full logs and results: aspect history info <id>`.

### Entries

Entries come from build events alone, never from guessing at text:

| Event | Entry | Group |
|---|---|---|
| Aborted `unconfigured_label` | A root whose loading failed (`loading`), unless every target naming it as a root cause has an entry of its own, as each target of a missing source file does (`_target_entry`) | target |
| Aborted `configured_label` with reason `analysis_failure` or `loading_failure` | A root whose analysis failed (`analysis`) | target |
| Aborted `pattern_expanded` with a failing reason and a description | The target patterns (`target pattern`) | target |
| Aborted `target_configured` or `target_completed` (not an aspect's) with a failing reason and a description | The target (`analysis`) | target |
| `TargetComplete` failed, with no failed action among its children and a `failure_detail` message | The target, its message quoted (`missing input file '//a:b'`) | target |
| `ActionExecuted` failed | The action | action |
| `TestResult` not `PASSED` (one of the failed statuses above) | The test: the last attempt of its first failed shard or run stands for it (`test_group`) | test |
| A failed target none of those is about and no root cause blocks | The lines of its own error the console ties to it (Console ties), else the reason Bazel gives for not building it there (Console ties), else `Bazel's events give no reason; its error is in the console` (`_NO_REASON`) | target, after the tests |
| None of those, no other errors, and Bazel exited non-zero | `✗ Bazel exited N`, quoting the raw log's last `ERROR:` lines, else a crashed server's `FATAL:` lines, else its last lines but progress (`_last_words`) | target |
| `BuildFinished` with an exit code named `INTERRUPTED` (a Ctrl+C), or none, the task cancelled and Bazel's client exiting 8, `INTERRUPTED`'s code (a Ctrl+C before Bazel published one, computing the main repo mapping) | `■ Bazel was interrupted (exit 8)`, its code the one Bazel's client exited with (a Ctrl+C that ended in the server being killed exits 1), else `BuildFinished`'s, after whatever else is listed and in place of the entry above; it counts as no failure (`counted`) | last |

Each label has one target entry. A test attempt Bazel posts twice is one. A
failed `TestRunner` action (a test Bazel failed itself) is an action entry
standing for its run and shard, until a `TestResult` of them comes with a log,
which replaces it. A flaky test's failed attempts make no entry in the summary;
the Failures tab lists them, marked.

The groups come in order, targets, actions, tests, each in the order Bazel
posted them. Each target blocked by a failed dependency (`blocked_targets`: its
root causes, from the `children` of its failed `TargetComplete` or Aborted
`TargetConfigured`, are other labels, and it has no entry) goes under the first
entry of its first root cause, `○ blocked: //a, //b, //c +4 blocked`; a root
cause with no entry gets a line of its own.

### Headings and excerpts

Each entry has a heading, `✗ <label>  <kind> · <details>`:

- **an action:** its mnemonic, `exit N` from `failure_detail`'s
  `spawn_exit_code` (the event's own `exit_code` is 1 for every failed spawn),
  or the status Bazel's tied line gives (`killed`); for a command that timed out,
  ran out of memory or could not start in its sandbox, that code in words
  (`timeout`, `out of memory`, `subprocess start failed`); and its location,
  from a tie.
- **a test:** `test`, its shard and run where it has more than one, then
  `failed 2 of 2 attempts` and the time (from 0.1s), or
  `timed out after 5.0s`.
- **a target:** `analysis` or `loading` and its location; a missing source's
  has no kind; target patterns that failed say `target pattern`, since a
  pattern can read as a label (`//nope:x` for a missing package).

The first five entries (`_EXCERPTED`) get an excerpt behind `│`: at most five
rows (`_EXCERPT_LINES`), each line at most 300 bytes and three rows, `│ …` where
lines are left out between two, `│ … N more lines` for those after the last.
Then `log <path>`, and another failed shard or run, or `log is only in the
remote cache`.

- **an action's excerpt:** the lines its ties quote, then what `std.excerpt`
  picks of its own log. With neither, its `failure_detail` message, unless its
  category and code say it is only Bazel's failed command (`COMMAND_FAILURES`:
  `spawn` with `non_zero_exit`, `timeout` or `out_of_memory`; `sandbox` with
  `subprocess_start_failed`). So a test Bazel failed itself quotes
  `Sharding requested, but the test runner did not advertise support for it`.
- **a test's excerpt:** its chosen attempt's `test.log`, Bazel's preamble left
  out, at most two lines of a timed-out one.
- **a target's excerpt:** Bazel's description, a Starlark `Traceback` cut as
  the console's recap cuts one, then the lines its ties quote. A target that is
  its own root cause with no description, and no line of its own tied, says
  `its package has an error`.

Past `--console:recap-max` entries (10 by default; `console_settings.recap_max`), the
heading says `Failures (first 10 of 14)` and the rest are counted:
`… and 4 more failures · aspect history info <id>`, or `… and 4 more failures`
for a run the history keeps no entry of.

### Console ties

Bazel's console adds to an entry only where a line ties to it exactly
(`console_ties`), and only once the build has ended, from the collector's
blocks. A tie that takes "the one" line below needs exactly one line to fit
(`_tie`): where several fit, as when two actions failed alike, the entry gets
none, never a guess. A header is Bazel's when Bazel coloured it, unless it
coloured none (`--color=no`). An `INFO: From` block is a tool's output, never
Bazel's, and so are the blocks after it that are the rest of a successful
action's output (`_absorb_tails`, which needs every action's events).

| Entry | Tie | Gives |
|---|---|---|
| A sandboxed action | The one header whose text after `failed: (<status>): `, with what follows it, is exactly its `failure_detail` message, a newline and its own output as Bazel relays it (stderr, then stdout where the console carried Bazel's stdout); past the relay cap, Bazel's line saying it skipped that very file | Location, status |
| A local or worker action | The one header naming `target <label>)` with `(Exit <code>)` whose next lines are exactly its own output | Location, `exit N` |
| An action whose output was not created | The one `output '<path>' was not created` (or `declared output '<path>' was not created by genrule`) line for its primary output | The line, quoted; location |
| Every action of a target | Every header naming `target <label>)`, where they all give one location | Location |
| A root whose analysis or loading failed | The one header with a location whose text is its description's first line (also after `Skipping '<pattern>': ` and Bazel's `Failed to parse target pattern even though …: ` for a pattern) | Location |
| A target named by its own error | Each `<label>: …` line (an attribute error) | The lines, quoted; location where they agree |
| A target a line names as its subject, a failed target with no record of its own too | Each `in <rule class> rule <label>: …` (a cycle, a rule's error) or `While resolving toolchains for target <label> (<config>): …` line, but one whose text is the target's description's first line again | The lines with the lines Bazel wrote with them, quoted; location where they agree |
| A target that failed with no action of its own | The one line ending `<label> failed: <message>`, else the one ending `failed: <message>` | Location |
| A root cause no line ties | For each target naming it alone, the one line ending `and referenced by '<target>'` | The lines without that end, quoted; location where they agree |
| A failed target with no record of its own that nothing above ties and no root cause blocks (an incompatible target requested explicitly) | With `--nokeep_going`, `BuildFinished`'s `failure_detail` message starting `Analysis of target '<label>' failed; build aborted: ` and not a placeholder cause (no console needed; the one console line saying that message, as far as the collector kept its lines and without trailing spaces, is claimed); else Bazel's `WARNING: errors encountered while analyzing target '<label>', it will not be built.`, exactly, with lines of its own other than a placeholder cause (`Analysis failed`, `Loading failed`, `Cannot compute config conditions`, `Analysis of target '<label>' … failed`: `not_built`), where every such warning gives the same lines | The message's rest, or the warning's lines, quoted; the summary keeps the last line (a dependency chain's `<-- …` reason) past the excerpt's cap |

Some lines are claimed without being quoted, so they are not listed again: a
line restating an action's message at its location;
`package contains errors: <pkg>: <text>` where an entry of that package quotes
`<text>`, or, with no text, is its own root cause with no description;
a line naming a target as its subject that says the target's description
again; `… <label> failed: …`, `Analysis of target '<label>' … failed` and,
with `--nokeep_going`, `Analysis of target '<label>' failed; build aborted`
for a label listed as a failure of its own; `package contains errors: <pkg>: Traceback …` where a block listed or
quoted already has that `Traceback`; and, for an interrupted build, the one
line whose text is `BuildFinished`'s `failure_detail` message (`ERROR: build
interrupted`), Bazel restating the outcome the mark says (`_claim_interrupted`;
an interrupted `test`, whose `BuildFinished` carries no message on Bazel 7, 8
and 9, ties by Bazel's own message for it, `build interrupted`).

### Other errors from Bazel

Every `ERROR:` block no tie claimed, but Bazel's closing lines (`Build did NOT
complete successfully` and the like) and any inside a tool's output, is listed
once under `── Other errors from Bazel ──` (`_other_errors`): its line and the
lines Bazel wrote with it (a `Traceback`'s frames), the workspace's path left
out (the one `BuildStarted` names, else, for a build whose events reach no
`BazelTrait.build_event` hook, the CLI's `bazel_root_dir()`), capped as the
entries are. A broken BUILD file has no event, so its errors land here. What
the collector's caps left out is counted on a line of its own.

### The counts line

```
193 built, 1 failed, 2 blocked · 47 tests passed, 2 failed · Bazel's raw log: <path>
```

`built` is each target whose `TargetComplete` succeeded; `failed` each label
with an entry that is no test's and no target pattern's (a pattern is a
failure, counted in `── Failures (N) ──` and the run's pair, but no target);
`blocked` the blocked targets;
the tests' counts are the Tests row's (`summary_counts`). On a terminal each
count is tinted as the TUI's Targets and Tests rows tint it, through the same
function (`term_text.tinted_count`): a non-zero built or passed count in
`success`, failed in `error`, flaky in `warning`; zeros, blocked and skipped
plain. With colour off the line is plain. It starts with
`interrupted · ` where `BuildFinished` says `INTERRUPTED` or the task was
cancelled. The raw log is named when it is kept (`build.output_log_kept`): always in
the history; for a task that keeps none, in a temp folder kept when the build
failed or the console hid lines, and otherwise removed when the task ends.
The counts come from build events alone: a build whose events reach no
`BazelTrait.build_event` hook (a task's own `ctx.bazel.build` that hands them
to none) has none, and its line is `Bazel's raw log: <path>`, or no line where
the log is not named.

### The Failures tab

The tab has a row per entry, in the summary's order and with its heading
(`failure_rows`, `listed_failures`), a flaky test's too, marked `~` and never
counted. A row too wide for the tab keeps whole fields, its last details
dropped first, then its label cut in the middle (`headed_row`). The chosen row
shows its excerpt under it (every row's with Ctrl+O). After them come the rows
of no record: a failed target with no reason (`✗ <label>  no log`), Bazel's
exit code (`■ Bazel was interrupted (exit 8)` where Bazel was interrupted),
each blocked target (`○ <label>  blocked by :x`), and, once the build has
ended, Bazel's other errors (`! …`). The tab's badge (`Failures ✗6 ○1`) and the
Results pane's `Failed` row count the build's pair (`failures.build_pair`, see
[The run's pair](#the-runs-pair)): each label with a failure of its own once,
however many rows it has (a test's attempts, a target's actions), a flaky
test's and an interrupted build's mark left out, and each blocked target once.
While the build runs the entries have no console ties, so no location: those
come when it ends.

### The run's pair

Every run's line (`└ ✗ exit 1 · 2 failed · 3 blocked`), in the pane, its
earlier runs, `aspect history info` and the view's header for a run of more
than one build, gives one pair, `history_query.failure_pair`, over the run's
builds, each a record's build summary or a live build's
(`failures.summary_of_build`), so a run read back says what it said live:

- **Across builds, each label once.** `failed` is the distinct labels of the
  rows the line lists with a failure of their own (`✗`, target patterns that
  failed among them, which the counts line counts as no target); `blocked` the
  distinct labels of its blocked rows (`○`), a label failed in any build of
  the run counted failed, its `○` row dropped.
- **The remainder.** Each build adds what it counted but named nowhere: its
  targets with a failure of their own (`targets_failed_own`), its failed
  target pattern entries (`target_pattern_failures`) and failed tests (a test
  that failed to build once, `tests_failed_to_build`) less the labels it named
  failed, and its `targets_blocked` less those it named blocked. Builds a run
  dropped, keeping only its newest, are counted by these sums alone.
- **The cap.** A summary lists 1,000 failures (`MAX_FAILURES`); past them it
  keeps their labels only (`unlisted_failed`, `unlisted_blocked`, a flaky
  test's dropped), which count as named, so a build run twice counts each
  label once, as the live run, which lists them all, does.
  `failures_not_listed` counts attempts, a flaky test's among them, and is
  not used for this CLI's summaries.
- **An older summary** with no `target_pattern_failures` counts its target
  patterns in `targets_failed_own`, so it adds none.
- **An older summary** (no `targets_failed_own`) counts each label it listed
  as its own, plus `failures_not_listed`; where it listed none, every failed
  target and test it counted. An empty summary (`{}`) counts none.

## The Details tab

Details lays the build out as the Aspect Web UI's Details tab does, from its
events and nothing else (`details_lines`): `BuildFinished`'s status and exit
code, `BuildStarted`'s uuid, start time, version, command, directories and
server pid, the end time and the elapsed time between them, the target patterns
(from the `pattern_expanded` events' ids, exactly as Bazel was given them,
repeats and all, since a negative one makes their order matter, then an Aborted
event's for one that failed to expand, once, where it is not among them), the
workspace status and build metadata, the explicit command line as one line a
shell reads back (`_command_line`: `bazel`, `OptionsParsed`'s explicit startup
options, the command, the patterns, its explicit command options, redacted and
quoted; the options before `--` and the patterns after it where one starts with
`-`, as the CLI passed them, and no patterns beside a `--target_pattern_file`),
wrapped in the pane at the spaces between its words (inside a word only where
it alone is wider than a row, `wrap_words`) and copied whole, byte for byte (the
CLI's BEP flags are in it twice, as it
passes them before the caller's flags, which a Bazel 7 or 8 that stops at an
unknown flag still reads, and again after, where they win), and its parsed
startup and command options that an rc file or the CLI gave, each a plain flag
(`_given`): one on the command line the CLI ran Bazel with, or one whose source
in Bazel's canonical command line is the CLI's (`client`, `command line`) or an
rc file's path. Those Bazel set itself are left out: a `default`, a `module
resolution`, its launcher's, and one with no source there, whose canonical form
is other text (`--client_debug=false` for `--noclient_debug`). Each list is
matched from its end, an option taking the last entry with its text still
untaken, as Bazel lists an option set twice that takes one value once.

Last, Option origins (`_origin_lines`) lists each command option the task's rc
and its call's `flags =` gave Bazel, with where it came from, `←` before it so
it reads without colour: `--jobs=8 ← .bazelrc:12 build:ci · via --config=ci
typed`. It is not read from the events: the CLI writes it once it has started
each Bazel invocation, from the rc model's origins
(`Bazelrc::resolve_with_options`) and the labels the task gave its call's
`flags =` (`flag_origins`), to `option_origins.json` in that invocation's
history folder, which a `ctx.std.history` record's build names as its
`option_origins_file` (its schema is in the README's history section), and
sends the same object in the bridge's `build` message, so a live run, one
reopened from its `ui.jsonl` and one reopened from its history files list the
same. The flags the runtime adds at the spawn (the event file, the profile),
the console's capture flags (`--isatty`, `--curses`, `--color`,
`--show_progress*`, which the call's `flags =` carry), the CLI's requests to
itself and startup options are not listed. The order is the order Bazel applies
them in, so the last of a flag listed is the one Bazel keeps: the options
riding `--default_override` first, by section (`common` before `build` before
`test`), then the literal ones, then the call's `flags =`. A two-token option
is one: a long `--flag value` as `--flag=value`, a short `-c opt` as `-c opt`,
as Bazel's `combined_form` gives it (the command line still carries the short
one as two tokens, which Bazel pairs). A flag whose value starts with `-` is
listed as two (`reads_as_value`): the CLI cannot tell such a value from the
next option, so it lists the tokens as passed; Bazel pairs them when the flag
takes a value. An origin is an rc file's line and section, `typed` (`typed with
--bazel-flag` through a task arg), a `BazelTrait` field, hook (the
`BazelTrait.rc_flags` hooks' flags among them, on `aspect build` and `test` as
under `run`) or transform, a task arg's value set in `config.axl`, the task's
default for its arg, `added by the task` (its call's own flags, its own
`base_flags`, or extras it layers on its rc), or `origin not known`. A config's
option then names each `--config` request that expanded it, innermost first.
Values are redacted as the rest of Details is, every word of an origin is
scrubbed of the task's secrets, each value is cut at 2 KiB, the file keeps the
first 500 options and none from the first that would take it past 256 KiB,
counting the rest, and a prune of the run's files removes it. Where Bazel read
its rc files itself (`rc_read_by_bazel`), only the source Bazel names for an
option in its canonical command line is known, and only sources that tie the
option to an rc are listed (`_rc_source`): an rc file's path, shortened, a
config's expansion (`expanded from --config=ci`), or the platform config
(`enabled by --enable_platform_specific_config`). An option an expansion flag
set (`expanded from option '--remote_download_minimal' (source /ws/.bazelrc)`)
is listed when that flag's own source ties it to an rc, as `expanded from
--remote_download_minimal, .bazelrc`. Each is shown with `read by Bazel`, then
the call's own `flags =`. The command line's options, Bazel's launcher's
(`options generated by bazel launcher`: every `--rc_source`,
`--default_override`, `--client_env`, `--client_cwd`) and client's (`client`:
`--isatty`, `--terminal_columns`), its defaults and a module's are left out,
and nothing else is guessed. Bazel 7 and 8 name no source there, so with them
only the call's own flags are listed.

## Known limits

**Runfiles middlemen on Bazel 7 and 8.** Those versions leave a runfiles
middleman they evaluate out of `[n / m]`, but count it among the action cache's
hits, or, when it ran, among `internal`, with no count of either per mnemonic.
So `local` (or `internal`) includes one for each test or binary target Bazel
checked again, and the parts add up to more than N: the lead then reads `≥` and
their sum, with nothing evaluated only. Bazel 9.3.3 counts every case below
right.

| Trigger | Bazel 8.9.0 | Bazel 7.7.3 |
|---|---|---|
| A `test` build after a server restart, the action cache intact | 57 parts of `[52 / 52]` | 63 parts of `[58 / 58]` |
| `test //tx:tnoshard` with a new disk cache | 8 parts of `[7 / 7]` | 8 parts of `[7 / 7]` |
| `test --nokeep_going` after a coverage run | 26 parts of `[25 / 26]` | 29 parts of `[28 / 29]` |

**Internal actions on Bazel 7 and 8.** Their `runner_count` runners, spawns and
`internal` together, add up to `actions_executed`, so where some actions have
more than one spawn, `internal` falls short by as many, and those internal
actions are evaluated only. A cold `test` of the same targets ends with `8
evaluated only` on 7.7.3 and 8.9.0, whose runners add up to their 58 and 52
executed actions, and with none on 9.3.3, whose runners add up to 73 for 62 executed, 37 of them internal.
The `?` overlay says so (`_ACTIONS_KEY`).

**`evaluated only` has no parts of its own,** on any version: actions Bazel found
unchanged, made by an identical action, or blocked by a failure are all
`evaluated only`. Bazel 7 publishes no `build_graph_metrics`. On Bazel 8 and 9,
`n - built - cleaned` matches the unchanged ones on a warm rerun (`[62 / 62]`,
10 built, 3 cleaned: 49) but not after `--nokeep_going` or across new targets,
and a Bazel 8 `test` build has more built than `[n / m]` counts (58 of
`[52 / 52]`), so the split does not use them.

**Live disk and remote hits count as `ok` until the end on Bazel 9.3.3.** The
compact execution log reaches the CLI only when the build ends there, so while it
runs every action that spawned is `ok`, a cache hit among them, and the headline's
hits are too few. `BuildMetrics` and the drained log put them right at the end.

**Bazel's counter can miss its tail.** It is best effort, and its last redraw
leaves out the execution progress, so a build whose last `[n / m]` was never
drawn reads short: its bar's label and evaluated count are the last seen, and
where its measured kinds outnumber that, the lead says `≥` their sum. Bazel drew
its final `[n / m]` in every run measured.

**A failed action whose spawn created its first output** is keyed in the
execution log by that file's id, not its path, so it can't be matched to its
failure: it can count as both `ok` and `failed`, its parts then past N. No
recording keeps an execution log, so the replay does not cover it.

**A tool's held last line in Bazel's colours.** Without every action's events,
a successful action's last line with no newline, which Bazel writes after its
next redraw, cannot be told from Bazel's next message where it starts with
Bazel's coloured `ERROR:`, and is listed under Other errors. That is every build
of the plain console unless your own flags or `ArtifactUpload` ask for every
action, and a build the TUI shows with a `--bes_backend` or a remote cache
Bazel uploads events to.

**What follows from an interrupt is listed.** An interrupted `test` stopped
during analysis ends with `ERROR: No test targets were found, yet testing was
requested`, Bazel's consequence of the interrupt rather than a failure of its
own, and it is listed under Other errors, the mark after it. Only Bazel
restating the outcome is claimed; claiming each line an interrupt can lead to
would be one more text rule for each. So is a Ctrl+C before Bazel published a
`BuildFinished`: its `ERROR: command interrupted while computing main repo
mapping` is listed, the mark after it.

## How it's verified

| Suite | What it checks |
|---|---|
| `aspect dev test-failure-replay` (`feature/failure_replay_test.axl`) | Every recorded failure through the summary and the Failures tab, against its golden; the counts and the parts' sum |
| `aspect dev test-failures` (`private/lib/failures_test.axl`) | One synthetic case per record, tie and entry rule |
| `aspect dev test-tui-actions` (`private/tui/actions_test.axl`) | The split, the evaluated count (`build_progress`, `evaluated_count`), the parts and evaluated only, the hit rate, the bar, the Targets rows and the `?` overlay, against real Bazel 9.3.3 builds' `BuildMetrics` (`_REAL`) and live event sequences; every row as wide as the screen from 40 to 200 columns |
| `aspect dev test-counts-tint` (`private/tui/actions_test.axl`) | The counts' tint, under a pinned theme: the failure summary's counts line and the TUI's Tests and Targets rows alike, zeros plain, and plain with colour off |
| `aspect dev test-tui` (`private/tui/render_test.axl`) | Layout, keys and golden frames (`crates/aspect-cli/tests/testdata/tui`) |
| `aspect dev test-tui-runs` (`private/tui/runs_list_test.axl`) | The bridge's messages into a run, and a run read back from what it sent equal to it live |
| `aspect dev test-bazel-console`, `cargo test -p axl-runtime`, `cargo test -p bazel` | The capture's `--show_progress_rate_limit=0.2` after the user's flags, none for a console shown as Bazel wrote it, and plain lines paced to the user's rate |

CI runs every `aspect dev test-*` suite through `tools/run-axl-suites.sh`, and
`test-tui` and `test-failure-replay` again with `CLICOLOR_FORCE=1`.

### The failure fixtures

`crates/aspect-cli/tests/testdata/failures` holds 49 failure shapes recorded on
Bazel 7.7.3, 8.9.0 and 9.3.3, 204 recordings with their variants (`noall`
without `--build_event_publish_all_actions`, `nocolor`, `merged`, `timestamps`,
`console_only`); its README gives the layout. For each recording the replay
reads the events as the runtime reads a `--build_event_json_file`, runs each
through `collect_event`, takes the collected errors from the recorded console
(`bazel.output._collected_errors`) and Bazel's last `[n / m]` from it, then
requires:

- the summary's `Failures (N)`, the tab's `✗` rows and the entries to agree;
- the summary's other errors and the tab's `!` rows to agree;
- a passing build to have no failures;
- the actions' measured kinds and what was evaluated only to add up to Bazel's
  last `[n / m]`, never less, and never more but on Bazel 7 and 8 (the runfiles
  middleman, the lead then `≥` their sum), where the recording has
  `BuildMetrics`.

Each recording runs after `bazel clean` with `--disk_cache=`, so its actions run
again; the recordings keep no execution log, so the split there is
`runner_count`'s.

To record one case, or every case, then rewrite the goldens and review the
diff:

```sh
tools/failure-fixtures/record.sh xn 9.3.3
aspect dev test-failure-replay --update --case=xn

tools/failure-fixtures/refresh_all.sh 7.7.3 8.9.0 9.3.3
aspect dev test-failure-replay --update
```

`record.sh` runs Bazelisk under `env -i` with a throwaway HOME and
`--nosystem_rc` (`env.sh`), its stderr on a 120-column pty. A case with an
`interrupt` file (`int`, `int_test`) is a Ctrl+C: its actions and tests get
`FX_INTERRUPT_MARKER`, a path in the scratch folder of the case and Bazel
version, cleared before each recording, and once an unsandboxed one has made
it, and a second more has gone by, the Bazel client is sent SIGINT, which makes
the recording deterministic. `fxpost.py` replaces
machine paths with placeholders (`${OUTPUT_BASE}`, `${WORKSPACE}`, `${HOME}`, …)
and drops the events the summary never reads. Its leak guard (`guard`) refuses a
recording that still names this machine's host (short or full), user or home as
a whole word or a path component, or Bazel's `_bazel_<user>`: `record.sh` deletes
it and exits 3. `FIXTURE_GUARD_ALLOW` lets a name that is an ordinary word stand
in text, and a fixture's own package names may stand as path components.
