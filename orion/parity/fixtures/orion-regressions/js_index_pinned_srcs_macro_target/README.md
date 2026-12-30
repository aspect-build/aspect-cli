# A pinned `srcs` entry naming a macro's target may hold any file

`lib/index.ts` imports `./data.json`, and `lib`'s `srcs` is marked `# keep`
and lists `index.ts` and `:jsons_files`, a target the `json_group` macro
creates under a name of its own, so no rule of the BUILD file is named
`jsons_files`. An entry naming no regular file of the package may hold any
file, so `lib` still provides `data.json`, as in aspect-gazelle: `app`,
importing `../lib/data.json`, depends on `//lib`, and `lib`'s own import is a
self-import, so its rule is unchanged.
