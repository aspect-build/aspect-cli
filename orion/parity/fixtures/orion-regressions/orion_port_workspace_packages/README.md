# Workspace packages providing their names, and a set of them in a fixed order

`aspect_gazelle/workspace.axl` adds a `workspace_package` in each package with a
package.json, providing its package name and its directory as symbols, with `deps`
imports of the names its `dependencies` and `devDependencies` give a `workspace:`
version (`left-pad`'s is not one). At the root, `workspace.yaml`'s `packages` list
gives a `workspace_set` whose `members` holds two constants and an optional import
of each listed directory; `libs/missing` has no package and is left out. An existing
rule's `deps` are replaced and its `tags` kept (`apps/web`); a package without
workspace dependencies gets no `deps` (`libs/util`).

aspect-gazelle wrote an attribute's constants first and its resolved labels after
them, deduplicated and sorted. `workspace.axl`, the port, resolves with the default
chain, which replaces each import where it stands; `members` is no attribute the
formatter sorts, so the port sorts the listed directories, whose labels then sort
the same way.
