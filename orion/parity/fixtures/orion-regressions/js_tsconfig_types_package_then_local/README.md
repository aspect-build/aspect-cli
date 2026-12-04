# A types entry and an import of one package depend on both packages

The root's pnpm project depends on `jquery` and `@types/jquery`, and its
`tsconfig.json` lists the `types` `jquery`, then `./local.d.ts`, which imports
`jquery`. aspect-gazelle keeps the later statement of `jquery`, the import of
`local.d.ts`; Orion merges both into one import that is not types-only, as the
import is not. Both give the `ts_config` `jquery` and `@types/jquery`. The
order that `js_tsconfig_types_local_then_package` reverses.
