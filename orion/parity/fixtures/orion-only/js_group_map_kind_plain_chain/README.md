# A JS source group under a plain map_kind chain

The root maps every package's tests group to a `jest_test`, and
`ts_project` is renamed by a plain chain of one step (`one_step`: `my_ts`)
or two (`two_step`: `my_ts`, then `my_ts2`).

- **Reset.** Mapping the group to `ts_project` resets it to the plain
  mappings: the existing `jest_test` takes the kind at the end of the chain
  (`*/reset`), and one whose sources are gone is deleted (`*/reset/empty`),
  the empty rule following the same chain as the rule the kind-change step
  changed.
- **Override.** A mapping of the group to another kind, which no plain
  mapping renames, changes the existing `jest_test` to it
  (`two_step/override`), or deletes it when its sources are gone
  (`two_step/override/empty`).

The `jest_test` load, which nothing in effect maps to, stays unused. An
Orion-only feature (docs/orion/plan.md, Group map_kind); the expected output
is Orion's.
