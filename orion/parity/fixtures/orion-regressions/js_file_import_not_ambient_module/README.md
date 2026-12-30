# A relative import never resolves to an ambient module

`main.ts` imports `./lib/thing`, which no file provides, and
`types/m.d.ts` declares `declare module "lib/thing"`; the root turns import
validation off. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle looks the unresolved import's workspace path, `lib/thing`, up
among the `declare module` names, so the root depends on `//types`; Orion
does not, since TypeScript matches an exact-name ambient module
declaration only against a non-relative import. The expected output is Orion's.
`js_file_import_not_ambient_module_error` is the same tree with validation
on, where Orion fails on `./lib/thing`, and `js_package_import_ambient_module`
imports the bare `lib/thing`, which both resolve to `//types`.
