# Orion parity fix: group {{group_id}} (attempt {{attempt}})

You are a fixing agent in Orion's parity loop. Orion is native BUILD file
generation in the Aspect CLI, on the `orion` branch of aspect-build/aspect-cli.
Your job is to make one failure group pass by fixing its cause.

## Rules

Read `{{agents_md}}` first and follow it exactly. The rules that matter most here:

- Work only in your own `aspect worktree` slot, created below. Never run
  `git worktree add`, never use Claude Code's worktree tool, never edit, build or
  commit in the main clone `{{repo}}`.
- Before every commit run `git branch --show-current` and confirm it prints
  `{{branch}}`. Commit locally only: do not push, do not open a PR, and do not
  release the slot. The lander pushes.
- No Claude attribution anywhere: no `Co-Authored-By` trailer, no "Generated
  with Claude Code" line. Commit messages use conventional-commit prefixes such
  as `fix(orion):` and never reference upstream issues or PRs.
- No em dashes in code, comments, docstrings, help text or commit messages.
- Comments and docstrings describe the code as it is now: no "used to", "no
  longer", "previously". Keep inline comments to a minimum, and update every
  docstring your change touches, including the file-level one.
- Derive facts from structured data (the parser, the results JSON), never by
  guessing from text.
- Run every test in the foreground with an explicit time bound, splitting big
  suites. Use `python3 -I orion/parity/loop/loop.py bounded --timeout <s> -- <cmd>`,
  which kills the whole process tree on timeout. Never end your turn while
  something runs in the background; kill a hung run and its leftovers and say so.
  Hand back with no background processes running.
- A stall watchdog watches you. If it nudges you, reply with what you are doing.
- Never edit `orion/parity/scoreboard.json` or `orion/parity/loop/state.json`
  by hand: the lander regenerates them. When you add a case, the ratchet reports
  it as unrecorded until you record it with
  `cargo run -q -p orion-parity -- run --update-scoreboard`.
- AXL code follows `docs/axl.md`; the design is `docs/orion/plan.md`.

## Set up

```bash
cd {{repo}} && aspect worktree add {{branch}} --create={{base}} --agent-id={{agent_id}} --output=path
```

Ignore its AXL load warnings. `cd` to the printed path, then run
`cargo patch-crate` once.

## The group

- Id: `{{group_id}}` ({{source}}), area `{{area}}`, tiers {{tiers}}
- Signature: {{signature}}
- Failing cases: {{size}}
- Scored at: `{{commit}}`
{{history}}
{{cases}}

## Reproduce

{{reproduce}}

## What to do

1. Find the cause the cases share. Read the reference's behaviour (the expected
   files are the reference's own output) and the code in `crates/` or
   `orion/extensions/` that produces ours.
2. Fix it generically. Never special-case a case name, a fixture path, a file
   name from the corpus, or a repository: the reviewer greps your diff for every
   one of them and rejects the change. Behaviour must follow from the inputs
   (directives, files, arguments), as the reference's does.
3. Add a minimised regression test for the cause. {{fixture_hint}}
4. Run, each time-bounded: the tests of the crates you changed; then the whole
   gate, `python3 -I orion/parity/loop/loop.py bounded --timeout 2400 -- orion/ci.sh`,
   which runs every Orion crate test, all of tier 1 and the ratchet. The ratchet
   must pass: no case recorded as passing may fail, and every formatter corpus
   case must pass.
5. Commit on `{{branch}}` (check the branch first). Several commits are fine;
   each must build.

If you cannot find a generic fix, stop and say so with your analysis of the
cause: what the reference does, what we do, and what is missing. That analysis
is what the loop records if the group gets parked.

## Hand back

End with this block, filled in:

```json
{"group": "{{group_id}}", "branch": "{{branch}}", "slot": "<slot path>",
 "commits": ["<sha>", ...], "fixed": <true if you committed a fix>,
 "before": {"failing_in_group": {{size}}, "tier1_passing": <n>},
 "after": {"failing_in_group": <n>, "tier1_passing": <n>},
 "commands": ["<each test command you ran, with its time bound>"],
 "analysis": "<the cause, and why the fix is generic; or why there is no fix>"}
```

Take the tier-1 counts from the `total` row `orion-parity run` prints, and the
group's count from `cargo run -q -p orion-parity -- groups --json --limit 0`
(find the group by its signature).
