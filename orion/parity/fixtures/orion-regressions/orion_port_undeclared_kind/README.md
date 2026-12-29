# A kind no language declares

`aspect_gazelle/apps.axl` adds an `x_app` that no extension registers, and
`apps.axl` is the port, a language that declares no kinds. Both accept the kind
and merge it as Gazelle merges a kind it has no information for:

- `fresh`: the rule is written with no load, since no language says where the kind
  comes from.
- `existing`: no attribute of the kind is mergeable, so the hand-written `srcs` and
  `out` keep their values and the generated `entry` is added.
