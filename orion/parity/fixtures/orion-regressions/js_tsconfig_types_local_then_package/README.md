# A types entry after an import of its package still depends on the package

The root's pnpm project depends on `jquery` and `@types/jquery`, and its
`tsconfig.json` lists the `types` `./local.d.ts`, which imports `jquery`, then
`jquery`. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle keeps the later statement of `jquery`, the `types` entry, which
adds only `@types/jquery`; Orion merges both into one import that is not
types-only, as the import of `local.d.ts` is not, and also adds `jquery`. The
expected output is Orion's. `js_tsconfig_types_package_then_local`, the entries
in the other order, depends on both packages in both.
