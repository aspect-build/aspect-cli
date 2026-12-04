# A relative import an ambient module names is unresolved

`main.ts` imports `./lib/thing`, which no file provides, and
`types/m.d.ts` declares `declare module "lib/thing"`; import validation is on,
the default. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle looks the unresolved import's workspace path, `lib/thing`, up
among the `declare module` names, so the root depends on `//types` and the
run exits 0; Orion does not, since TypeScript matches an exact-name ambient
module declaration only against a non-relative import, so it fails on the unknown
`./lib/thing` and writes nothing. The expected output is Orion's.
`js_file_import_not_ambient_module` is the same tree with validation off, and
`js_package_import_ambient_module` imports the bare `lib/thing`, which both
resolve to `//types`.
