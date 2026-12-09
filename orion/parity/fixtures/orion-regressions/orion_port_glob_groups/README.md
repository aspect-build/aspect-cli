# Directive-named source groups and a lockfile query, two extensions in one file

`aspect_gazelle/groups.axl` holds two aspect-gazelle extensions. `bundle_groups`
reads a `[]string` property whose every `# gazelle:bundle_group <name> <glob>...`
line names a source group, returns those groups from `prepare`, and in `declare`
walks them with `dir(ctx.sources)`, adding a `bundle` per group. A directory's own
lines replace the ones it inherits (`web/app/snap`); one without lines inherits them
(`web/app/tests`, `web/app/more`, `web/app/none`). The root's
`generation_mode update_only` makes the files of subdirectories without a BUILD file
sources of the package above.

A group that matches nothing is removed and added again with its empty list, which
aspect-gazelle leaves out: the stale `text` rule of `web/app/tests` goes, as the
removal applies again after resolution, and `web/app/more`, which had none, gets a
bare one. `len(ctx.sources)` counts the sources of every group, so `web/app/none`,
where no group matches a file, keeps its stale rule.

`lock_members` queries `web/workspace.lock.yaml` with `YamlQuery` and turns the
`libs/<name>` keys of `members` into labels in other packages.

`groups.axl` is the port: the groups go to `ctx.data` in `configure`, from
`ctx.directives`, and filter a static group that claims every file; a removal
applies only where the BUILD file has the rule, as aspect-gazelle's did; the query is
AXL over `generate.extract.yaml_document`; one `use_generate_language` line declares both
languages.
