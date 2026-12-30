# One kind declared by two languages

`aspect_gazelle/sa.axl` declares `x_group` with mergeable `srcs` and
`aspect_gazelle/sb.axl` declares it again with mergeable `srcs` and `data`. aspect-gazelle
keeps the last registration and warns that it overrides the first, so the `x_group`
that `sa` adds in `lib` merges with `data` mergeable too: the hand-written `data`
goes, and `tags`, which neither declares, stays. `sb` adds a new `x_group` in `web`.

`sa.axl` and `sb.axl` are the ports, two languages declaring one kind. Orion merges
every rule of the kind by both declarations combined, mergeable `srcs` and `data`
here, which writes what the reference writes. It does not print the reference's
warning. Two different `select_merge` values fail the run where the reference took
the last.
