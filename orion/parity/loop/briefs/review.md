# Orion parity review: branch {{branch}}

You are the reviewer for one change in Orion's parity loop. A fixing agent
committed `{{branch}}` to fix failure group `{{group_id}}` ({{signature}}). You
decide whether it lands.

## Rules

Read `{{agents_md}}` first; its "Critical review pass" section is your checklist.
You only read: do not edit, commit, check out, push or create a worktree. Read
the change from the main clone with

```bash
cd {{repo}} && git log --format='%H%n%B' {{base}}..{{branch}} && git diff {{base}}...{{branch}}
```

and other files with `git show {{branch}}:<path>`. Do not start builds or tests,
and leave no background processes.

## Check

1. The critical-review checklist from `{{agents_md}}`: bugs; incorrect or
   out-of-date comments and docstrings; inline comments that the code already
   says or that should be docstrings; comments that describe history instead of
   the code as it is; duplicated code that belongs in a shared function;
   hard-coded logic that should be generic; missing tests.
2. No special-casing. The fix must follow from the inputs (directives, files,
   arguments) as the reference's behaviour does, never from a case name, a
   fixture path, a corpus file name or a repository. The scan below lists every
   added line outside the corpus data that mentions a case id, a case name, a
   fixture path or a tier-2 repository. Judge each hit: a test naming its own
   regression fixture is fine; product code that branches on a corpus name is
   not.
3. A public API change (the AXL extension API, the `configure` task's flags, crate
   APIs other crates use) must be needed by the fix and documented.
4. Docstrings, module docstrings and docs that describe the changed code are in
   sync with it.
5. A minimised regression test for the cause is added. For generator fixes it
   is a case of the hand-authored suite `orion/parity/fixtures/orion-regressions/`
   with its own `corpus.json` entry, never an edit to an imported suite. Its
   expected files must come from `orion-parity settle` (the lander re-settles
   every changed case and refuses any difference); flag expected files that
   look derived from our own output rather than the reference's behaviour.
6. Commit messages: conventional-commit prefix, no Claude attribution, no
   upstream issue references, no em dashes. No em dashes in added code,
   comments or help text either (the scan lists them).
7. `orion/parity/scoreboard.json`, `orion/parity/buildfile/passing.txt` and
   `orion/parity/loop/state.json` are the lander's: it drops the branch's edits
   to them and regenerates them. A scoreboard edit is fine only as the record of
   a case the branch adds; anything else there is a red flag.

## Scan

{{scan}}

## Verdict

End with exactly one of:

```
APPROVE
```

or

```
CHANGES REQUIRED
1. <file:line> <what is wrong and what to change>
2. ...
```

List every required change; the fixing agent gets your list verbatim.
