# Metadata attributes from YAML paths, all or nothing

`aspect_gazelle/meta.axl` adds a `svc_test` of each package's `.test.js` files, from
a named source group, and removes it where there are none (`svc/empty`). Three
`YamlQuery` paths into the package's `meta.yaml`, one through a key with a dash and
one through a list index (`.["service-info"].alerts.groups[0].name`), give
`meta_project`, `meta_team` and `meta_group` only when all three are set
(`svc/api`); a partial file adds none and a merge drops the existing one
(`svc/web`, which keeps its unmerged `size`).

`meta.axl` is the port: the paths are walks over `generate.extract.yaml_document`,
a step that finds no key or index giving None as yq gave null. Every value here is
a string: `yaml_document` gives numbers and booleans as their text too.
