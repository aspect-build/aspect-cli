# A pinned `srcs` entry naming a rule may hold any file

`lib/index.ts` imports `./data.json`, and `lib`'s `srcs` is marked `# keep` and
lists `index.ts` and `:more`, a `filegroup` of the package holding `data.json`.
An entry naming a rule of the package may hold any file, so `lib` still
provides `data.json`, as in aspect-gazelle: `app`, importing
`../lib/data.json`, depends on `//lib`, and `lib`'s own import is a
self-import, so its rule is unchanged.
