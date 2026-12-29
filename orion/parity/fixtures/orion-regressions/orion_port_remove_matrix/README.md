# Removing a rule: kinds, attributes and `map_kind` crossed

`aspect_gazelle/remover.axl` calls `ctx.targets.remove("stale")` in every directory,
or `ctx.targets.remove("stale", kind)` where `_BY_KIND` names a kind, and
`ctx.targets.remove("gone")` in `mark_maps_last`. It adds a `lint_test` named `fresh`
in `direct_generated` and `through_filegroup_generated`, and a `my_rule` named
`fresh` in `generated_undeclared`; `remover.axl` is the port. Both declare `lint_test`
(`srcs` non-empty and mergeable), `data_test` (`srcs` and `data` non-empty, `srcs`
mergeable), `bare_test` (`srcs` mergeable, registered without `NonEmptyAttrs`, which
the port declares as `non_empty = []`) and `dep_test` (`srcs` and `deps` non-empty,
`srcs` mergeable, `deps` merged after resolution). Neither declares `my_rule`,
`my_wrap`, `filegroup` or `alias`; `orion_port_remove_matrix_declared` declares the
last two.

Both tools remove by aspect-gazelle's merge, Gazelle's on a kind table that holds
only declared kinds:

1. The mark is of `kind`, or of the rule's kind as the file spells it, and takes one
   `map_kind` step. A rule takes its whole chain, and so does a first argument that
   names a declared kind (`maybe(lint_test, ...)`); aspect-gazelle maps none naming
   a kind no language declares, a `filegroup` included, which
   `orion_port_remove_maybe_generic` covers.
2. It matches the file's rule of the name when that rule's kind, its whole
   `map_kind` chain applied, or the kind an `alias_kind` wrapper wraps, is the mark's;
   otherwise the rule stays.
3. Its kind info is that of the kind the directory last mapped to the mark's kind,
   by a generated, existing or marked rule, when one was mapped there, else that of
   the mark's kind; a kind no language declares has none.
4. `# keep` keeps the rule. Otherwise the merge clears the info's mergeable
   attributes, and after resolution its resolve attributes, values marked `# keep`
   aside, and deletes the rule unless one of its non-empty attributes is left.
   Without info nothing is cleared, and only a `filegroup` without `srcs` or an
   `alias` without `actual` goes, by the rule's kind once mapped. Whether a rule of
   an `alias_kind` wrapper is left empty is decided by the info of the kind it wraps,
   found as in 3.

| Directory | `stale` in the file | `map_kind` | Mark and info | `stale` after |
| --- | --- | --- | --- | --- |
| `declared` | `lint_test`, `srcs` | | `lint_test`, its own | deleted |
| `declared_bare` | `lint_test`, `tags` | | `lint_test`, its own | deleted |
| `declared_by_kind` | `lint_test`, `srcs` | | `lint_test` named, its own | deleted |
| `wrong_kind` | `lint_test`, `srcs` | | `data_test` named | kept: no match |
| `non_empty_left` | `data_test`, `srcs`, `data` | | `data_test`, its own | kept, `srcs` cleared |
| `no_non_empty` | `bare_test`, `srcs`, `tags` | | `bare_test`, no non-empty attributes | deleted |
| `undeclared` | `my_rule`, `srcs` | | none | kept |
| `undeclared_bare` | `my_rule`, `data` | | none | kept |
| `filegroup` | `filegroup`, `srcs` | | none | kept |
| `filegroup_bare` | `filegroup`, `data` | | none | deleted |
| `filegroup_bare_by_kind` | `filegroup`, `data` | | `filegroup` named, none | deleted |
| `filegroup_bare_kept` | `filegroup`, `data`, `# keep` | | none | kept |
| `alias` | `alias`, `actual` | | none | kept |
| `alias_bare` | `alias`, `tags` | | none | deleted |
| `direct_alone` | `my_lint_test`, `srcs` | `lint_test` to `my_lint_test` | `my_lint_test`, none: nothing mapped | kept |
| `direct_generated` | `my_lint_test`, `srcs` | the same | `my_lint_test`, `lint_test`'s: `fresh` mapped | deleted |
| `direct_declared_spelling` | `lint_test`, `srcs` | the same | `lint_test` to `my_lint_test`, `lint_test`'s | deleted |
| `direct_by_mapped_kind` | `my_lint_test`, `srcs` | the same | `my_lint_test` named, none | kept |
| `chain_declared_spelling` | `lint_test`, `srcs` | `lint_test` to `mid_lint_test` to `my_lint_test` | one step, `mid_lint_test` | kept as `my_lint_test`: no match |
| `to_filegroup_bare` | `filegroup`, `data` | `lint_test` to `filegroup` | `filegroup`, none | deleted |
| `to_filegroup_declared_spelling` | `lint_test`, `srcs` | the same | `lint_test` to `filegroup`, `lint_test`'s | deleted |
| `through_filegroup_bare` | `filegroup`, `data` | `lint_test` to `filegroup` to `my_fg` | `filegroup` to `my_fg`, none | kept as `my_fg` |
| `through_filegroup_generated` | `my_fg`, `srcs` | the same | `my_fg`, `lint_test`'s: `fresh` mapped | deleted |
| `from_filegroup` | `filegroup`, `srcs` | `filegroup` to `my_fg` | `filegroup` to `my_fg`, none | kept as `my_fg` |
| `from_filegroup_bare` | `filegroup`, `data` | the same | `filegroup` to `my_fg`, none | kept as `my_fg`, no generic kind |
| `custom_to_filegroup` | `my_rule`, `srcs` | `my_rule` to `filegroup` | `my_rule` to `filegroup`, none | kept as `filegroup` |
| `custom_to_filegroup_bare` | `my_rule`, `data` | the same | `my_rule` to `filegroup`, none | deleted |
| `custom_to_alias_bare` | `my_rule`, `tags` | `my_rule` to `alias` | `my_rule` to `alias`, none | deleted |
| `resolve_non_empty` | `dep_test`, `srcs`, `deps` | | `dep_test`, its own | deleted: `deps` goes after resolution |
| `kept_value` | `lint_test`, `srcs` with its value marked `# keep` | | `lint_test`, its own | kept |
| `alias_kind` | `my_wrap`, an `alias_kind` of `lint_test`, `srcs` | | `my_wrap`, none | kept |
| `alias_kind_by_kind` | the same | | `lint_test` named, its own | deleted |
| `alias_kind_bare` | `my_wrap`, an `alias_kind` of `lint_test`, `tags` | | `my_wrap`, none, emptiness by `lint_test`'s | deleted |
| `alias_kind_filegroup_bare` | `my_fg`, an `alias_kind` of `filegroup`, `data` | | `my_fg`, none, emptiness by `filegroup`'s: none | kept |
| `alias_kind_mapped_bare` | `my_wrap`, an `alias_kind` of `my_lint_test`, `tags`, beside a `lint_test` | `lint_test` to `my_lint_test` | `my_wrap`, none, emptiness by `my_lint_test`'s: `lint_test`'s, the `lint_test` mapped | deleted |
| `alias_kind_mapped_alone_bare` | `my_wrap`, an `alias_kind` of `my_lint_test`, `tags` | the same | `my_wrap`, none, emptiness by `my_lint_test`'s: none, nothing mapped | kept |
| `self_map` | `lint_test`, `srcs` | `lint_test` to `lint_test` | `lint_test`, its own | deleted |
| `maybe_declared` | `my_lint_test`, `srcs`, beside a `maybe(lint_test, ...)` | `lint_test` to `my_lint_test` | `my_lint_test`, `lint_test`'s: the argument mapped | deleted, the argument mapped |
| `existing_undeclared_last` | `my_lint_test`, `srcs`, beside a `my_rule` | `lint_test` and `my_rule` to `my_lint_test` | `my_lint_test`, none: the `my_rule` mapped last | kept |
| `mark_maps_last` | `my_lint_test`, `srcs`, beside a `lint_test` and a `my_rule` named `gone` | the same | `my_lint_test`, none: the mark of `gone` mapped `my_rule` last | `stale` and `gone` kept |
| `generated_undeclared` | `lint_test`, `srcs` | `my_rule` to `lint_test` | `lint_test`, none: the generated `my_rule` mapped | kept |

The reference indexes a removed rule nowhere, in a package it updates or one it
only indexes, unless the extension adds a rule of its name, so this case runs an
update only.
