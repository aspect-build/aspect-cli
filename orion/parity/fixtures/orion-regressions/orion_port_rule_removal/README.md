# Removing a rule by name, or by name and kind

`aspect_gazelle/removal.axl` calls `ctx.targets.remove` in each directory, and
`removal.axl` is the port, which calls `ctx.targets.remove` with the same arguments.
Both remove a rule only when the directory's BUILD file has a rule of that name, as
a rule of the given kind or else of the rule's own kind, and then only when Gazelle's
merge would delete it:

- `unknown`: the rule's kind, a macro, has no kind information, so it stays.
- `declared`: a `lint_test` without `# keep` loses its `srcs` and goes, and so does
  its load.
- `kept`: the same rule under `# keep` stays.
- `other_kind`: `remove("stale", "lint_test")` names a kind the rule does not have,
  so the `genrule` stays.
- `readd`: a rule removed and added under one name is replaced: the new rule goes at
  the end of the file and the hand-written `size` goes with the old rule.
- `fresh`: removing a name no rule has does nothing, and the rule added under it is
  new.
- `mapped`: the rule's kind is the `map_kind` target of `lint_test`, which no
  language declares, so it stays.

A `filegroup` is left out: the reference's kind table lacks Gazelle's generic kinds,
so it never deletes one, where Orion deletes an emptied `filegroup` as Gazelle does
(`aspect-gazelle-orion/starzelle/rule-removal`).
