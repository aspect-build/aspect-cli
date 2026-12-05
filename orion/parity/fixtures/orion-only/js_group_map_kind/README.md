# A JS source group mapped to a kind of its own

The root maps every package's tests group to a `jest_test` macro with
`# gazelle:map_kind ts_project:{dirname}_tests jest_test //tools:jest.bzl`,
the syntax of aspect-gazelle#443. New packages get a `ts_project` library and
a `jest_test` (`defaults`, `app`), and no `jest_test` load without tests
(`no_files`).

- **Kind change to the group's kind.** An existing `ts_project` or
  `js_library` of the tests group's name becomes a `jest_test` through the
  core's kind-change step (`added`, `from_js_library`, whose unused
  `js_library` load goes); an existing `jest_test` merges as usual
  (`existing`).
- **Kind change back.** A subdirectory's own mapping overrides the root's
  (`override`, inherited by `override/sub`), and mapping the group to
  `ts_project` resets it to the plain mappings (`reset`); the existing rule of
  the kind the root named changes kind, or goes when its sources are gone
  (`reset/empty`). A new mapping after the old one in the same file switches
  the kind in place (`switch`). The `jest_test` load, which nothing in effect
  maps to, stays unused, as a load of a kind `map_kind` renamed away stays.
- **Groups by name.** A rename below keeps the mapping (`inherit_renamed`); a
  mapping names the group by its name where it is declared, and the nearest
  one wins after a rename back (`renamed_group`, `renamed_group/back`). A
  group generated as `js_library` maps by the `ts_project` key (`js_group`),
  and a library group maps as any other (`lib_mapped`).
- **Plain `map_kind`.** The library follows the plain mapping beside a group
  mapping (`combo`); a plain mapping of the group's kind chains on from it,
  renaming the existing rule as any rule of a mapped kind (`chain`).
- **`# keep`.** A kept rule keeps its kind (`keep_rule`); kept `srcs` of the
  group's rule are its sources (`keep_attr`).
- **Removal and regrouping.** A group with no sources left loses its rule and
  load (`now_empty`); files that move to another group leave the mapped rule
  (`regrouped`), or empty it (`regrouped_all`).

An Orion-only feature (docs/orion/plan.md, Group map_kind); the expected
output is Orion's.
