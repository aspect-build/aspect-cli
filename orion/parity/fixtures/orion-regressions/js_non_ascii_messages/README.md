# JS messages quote non-ASCII text as Go does

aspect-gazelle quotes the attribute a `js_tsconfig_ignore` directive cannot
ignore, and the import and file of an unknown dependency, with Go's `%q`,
which keeps printable non-ASCII characters such as `é` where Starlark's `%r`
escapes them. The unknown import of `café.ts` fails the run, since import
validation defaults to `error`.
