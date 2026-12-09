# A bare import a tsconfig maps resolves to its target

The root's tsconfig maps `foo` to `lib/foo`, and `main.ts` imports `foo`
alone, so the root depends on `//lib`, in aspect-gazelle and Orion alike. The
boundary of `js_duplicate_spelling_bare_last`, where `main.ts` also imports
`./foo`.
