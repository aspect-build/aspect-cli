# A pinned `srcs` entry naming a rule a file shares its name with

`lib/index.ts` imports `./data.json`, and `lib`'s `srcs` is marked `# keep`
and lists `index.ts` and `:assets`, a `filegroup` of `data.json`. The package
also has a regular file named `assets`. Bazel resolves `:assets` to the rule,
which may hold any file, so `lib` still provides `data.json`, as in
aspect-gazelle: `app`, importing `../lib/data.json`, depends on `//lib`, and
`lib`'s own import is a self-import, so its rule is unchanged.
