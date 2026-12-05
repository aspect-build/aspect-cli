# A relative import is never read as an npm package

`app/main.ts` imports `../jquery/l10n.json`, a file of the workspace no rule
lists, and the root's pnpm project depends on `jquery` and `@types/jquery`.
A known difference (docs/orion/plan.md, Known differences): aspect-gazelle
reads the path's first segment as a package when no rule provides the path,
so `app` depends on `//:node_modules/jquery` and `//:node_modules/@types/jquery`;
Orion reads it as the file `jquery/l10n.json`, of the `//jquery` package, which
no rule there holds, so it reports the import, and with validation on, the
default, the run fails and writes nothing (see also `js_subpackage_asset`). The
expected output is Orion's. `js_file_import_not_package_bare` is the same tree importing the bare
`jquery/l10n.json`, which both resolve to the package.
