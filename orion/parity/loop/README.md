# The Orion parity loop

The deterministic tooling behind the agent loop in `docs/orion/plan.md` ("The
agent loop"). A supervising Claude Code session orchestrates; these commands do
the scoring, picking, briefing, landing and bookkeeping.

```bash
python3 -I orion/parity/loop/loop.py <command> [--help]
```

Every command prints one JSON document on stdout (`brief --text` prints the brief
itself). Exit codes: 0 done, 2 error (`{"status": "error", "error": ...}`), 3
`land` refused the branch, 4 `land` could not push, 124 `bounded` timed out.

| File | What it is |
| --- | --- |
| `loop.py` | the commands |
| `looplib.py` | groups document, state, pick, ratchet and progress logic |
| `checks.py` | the time-bounded parity runs |
| `land.py` | sync, land and publish, in git |
| `briefs.py`, `briefs/*.md` | the fix and review briefs, and the diff scan |
| `order.json` | the language order: areas and the suites and languages in each |
| `state.json` | per-group attempts, outcomes and parking (committed) |
| `test_loop.py` | the tests; `orion/ci.sh` runs them |
| `../parked/<id>.md` | the analysis of each parked group |

## Setup, once per supervisor session

The supervisor works in its own slot, the lander checkout, on the local branch
`orion-land`. Fix agents create their own slots; nothing runs in the main clone.

```bash
cd /Users/greg/aspect/aspect-cli
aspect worktree add orion-land --create=origin/orion --agent-id=<session>-lander --output=path
cd <printed path> && cargo patch-crate
```

## One tick

1. **Sync.** `loop.py sync` fetches `orion` and resets `orion-land` to it.
   Prints `{"commit", "branch"}`.

2. **Score.** `loop.py score` runs tier 1 (`orion-parity run --keep-output`
   and `groups --json --limit 0`), tier 2 (`tier2 fetch` and `tier2 run
   --keep-output` of the PR job's selection, the tiny and small repositories
   that are not held out; `--tier2 all` runs every repository, `--tier2 none`
   none) and the formatter corpus test, each time-bounded, and writes the groups
   document to `target/orion-parity/loop/groups.json`, with each case's expected
   and actual output kept in `target/orion-parity/loop/groups-output/<case id>/`
   (tier 2's in `groups-output-tier2/`). Prints `{"commit", "engine",
   "groups_json", "groups", "groups_by_area", "cases", "failing", "by_tier"}`,
   where `by_tier` counts cases, failing cases and failing held-out cases per
   tier. `land` scores with the same `--tier2` selection. Copy the document to a
   per-tick file, say `target/orion-parity/loop/tick-<n>.json`, and pass it as
   `--groups` and `--before` below, so every step of the tick sees the same groups.

   The document (`looplib.py` has the full schema):

   ```text
   {"version": 1, "commit", "engine",
    "groups": [{"id", "source": "parity"|"buildfile", "dims", "signature", "size",
                "members", "suites", "languages", "tiers", "holdout", "gating",
                "area", "rank"}, ...],     # in pick order
    "cases": {<id>: {"source", "status", "tier", "holdout", ...details when failing}}}
   ```

   A failing parity case's details include `diffs`: unified diffs, expected
   against actual, of up to 3 files its mismatches name, 60 lines each, and its
   `fixture` (tier 1) or `recipe` (tier 2: repository, commit, mutation and file).
   A tier-2 group's area is the last one, in `order.json`'s order, that one of
   its repositories' languages matches (`"tier": 2` rules), and within an area
   it ranks after tier 1. Its held-out members, like tier 1's, are only counted
   in a brief (`holdout` in a picked group is that count).

   Group ids are stable: `orion-parity groups` hashes the dimensions and the
   signature (FNV-1a), and formatter groups (`set,category,buildtools`) use the
   same hash. Formatter case ids are prefixed `buildfile/`.

3. **Pick.** `loop.py pick -n <N> --groups <tick> [--exclude <in-flight id>]...`
   prints

   ```text
   {"commit", "window": [<areas picked from>],
    "picked": [{"id", "source", "area", "rank", "dims", "signature", "size",
                "suites", "languages", "tiers", "holdout", "gating", "attempt",
                "reopened"}],
    "to_park": [{"id", "signature", "attempts", "no_progress"}],
    "parked": <parked groups skipped>, "excluded": [...]}
   ```

   Order: language area (`order.json`, the plan's language order), then tier,
   then held-out groups last, then groups with no gating member last, then size.
   `--window 1` (the default) picks only from the first area that still has an
   eligible group; parked and in-flight groups are not eligible, so the window
   moves on when an area is done or fully in flight. No two picked or in-flight
   groups share a case. Groups in `to_park` go to step 8.

4. **Fix.** For each picked group:
   `loop.py brief fix --group <id> --groups <tick> --session <session>` prints
   `{"group", "branch", "agent_id", "attempt", "brief"}`. Launch one fixing agent
   per group with `brief` as its prompt, in the background, and run the stall
   watchdog on every agent (`bash ~/.claude/scripts/watch-agents <tasks_dir>
   <ids>`, one process). The agent creates slot `branch` from `origin/orion`
   with `--agent-id=<agent_id>`, commits there, and hands back a JSON block with
   its commits, before and after counts and analysis.

5. **Review.** For each handed-back fix:
   `loop.py brief review --group <id> --branch <branch> --groups <tick>` prints
   `{"group", "branch", "brief"}`, with the scan of the branch's added lines
   (corpus tokens, em dashes) inside. Launch a separate reviewer agent with it.
   It ends with `APPROVE` or `CHANGES REQUIRED` and a numbered list; send the
   list to the fixing agent and review again. `loop.py scan --group <id>
   --branch <branch> --groups <tick>` prints the scan alone:
   `{"hits": [{"path", "line", "token", "why", "text"}], "em_dashes": [{"path",
   "line", "text"}]}`.

6. **Land**, one branch at a time:
   `loop.py land --branch <branch> --group <id> --before <tick>` prints

   ```text
   {"status", "branch", "base", "attempts",
    "groups": {<id>: {"fixed": [...], "before", "after", "no_progress", "to_park"}},
    # landed:           "commit", "improvements", "groups_json"
    # conflict:         "conflicts": [paths]
    # regressed:        "regressions": [{"id", "status"}]   (status "missing" if it did not run)
    # ci-failed:        "log", "tail"
    # rejected-commits: "problems": [...]
    # unsettled:        "problems": [{"id", "problem", "files" | "tail"}]
    # empty, push-failed}
   ```

   It rebases the branch onto `origin/orion` in the lander checkout (the fix
   branch itself is not moved), refuses on conflicts outside the bookkeeping
   files, on Claude attribution, issue references or em dashes in commit
   messages, on any case recorded as passing that fails (a tier-2 case only when
   its repository is in the `--tier2` selection the score ran), and on a
   hand-authored regression case whose committed expected output differs from
   what `orion-parity settle` writes from the pinned reference; then regenerates
   `scoreboard.json`, `passing.txt` and the selected repositories' cases in
   `tier2/scoreboard.json`, runs `orion/ci.sh`, records the attempt
   in `state.json`, commits that, and pushes with `git push origin
   HEAD:refs/heads/orion` after checking `git branch --show-current`. When
   `orion` moved meanwhile it fetches and starts over, up to `--retries` (3).
   Time bounds: `--score-timeout` (1200 s per scoring command), `--ci-timeout`
   (2400 s).

   On `landed`, release the agent's slot. On `conflict`, `regressed`,
   `unsettled`, `ci-failed` or `rejected-commits`, send the details to the fixing agent and
   land again after it commits. When the attempt is abandoned instead, go to
   step 7.

7. **Record** an attempt that ended without landing:
   `loop.py record --group <id> --outcome <rejected|regressed|conflict|ci-failed|rejected-commits|no-fix|stalled> --branch <branch> --groups <tick>`
   commits and pushes the state change the same way and prints
   `{"group", "commit", "entry", "to_park"}`. Release the agent's slot.

8. **Park** a group after three attempts in a row without progress (`to_park`
   from `pick`, `land` or `record`): write the last fixing agent's analysis (the
   cause, what the reference does, what is missing; no em dashes, no issue
   references) to a file, then
   `loop.py park --group <id> --analysis <file> --groups <tick>`. It writes
   `orion/parity/parked/<id>.md`, marks the group parked with a digest of its
   members, pushes, and prints `{"group", "commit", "analysis", "entry"}`. A
   parked group is picked again (with `"reopened": true`) only once its member
   set changes.

Before ending the tick, check that no agent or command is still running.
Merging `origin/main` into `orion` (daily) is not part of the tick.

## State

`state.json` maps each attempted group id to `attempts`, `no_progress`
(consecutive attempts that made no member pass), `last_outcome`
(`landed`, `landed-no-progress` or a `record` outcome), `last_branch`,
`last_commit`, `size`, `members_digest`, `parked`, `parked_digest` and
`analysis`. Only `land`, `record` and `park` change it, each as its own commit
on `orion`. The lander drops a fix branch's edits to it, to
`orion/parity/scoreboard.json`, to `orion/parity/tier2/scoreboard.json` and to
`orion/parity/buildfile/passing.txt`, and regenerates them; a fix branch touches the scoreboard only to record a case it
adds (`orion-parity run --update-scoreboard`), so its own ratchet run passes.

## Engine

The engine that scores is one setting: `engine::DEFAULT` in
`crates/orion-parity/src/engine.rs`, overridden by `ORION_PARITY_ENGINE`.
`orion-parity run` (and so `orion/ci.sh`), `score` and `land` all use it;
`--engine` on `score` and `land` sets `ORION_PARITY_ENGINE` for their runs.

## Regression cases

Fix agents add minimised regression cases to the hand-authored suite
`orion/parity/fixtures/orion-regressions/<case>/` with their own `corpus.json`
entries; the importer never rewrites that suite. Expected output comes only from
`cargo run -q -p orion-parity -- settle --case orion-regressions/<case>`, which
runs the pinned reference (the binaries `orion/parity/reference/build.sh`
caches) and refuses if it cannot run the case or exits with another code than
`--expect-exit-code`.

## Running commands with a time bound

`loop.py bounded --timeout <seconds> -- <command>` runs a command in the
foreground in its own process group and kills the whole group on timeout (exit
124). The briefs tell agents to use it, since this machine has no `timeout`.
