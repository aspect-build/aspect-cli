# An unresolved relative import fails beside a bare one of the same name

The root's tsconfig maps `foo` to `lib/foo`, and `main.ts` imports `foo`,
then `./foo`, which no file provides. aspect-gazelle keeps the last
statement for the name, `./foo`; Orion keeps both. Both fail on `./foo` and
write nothing. The order that `js_duplicate_spelling_bare_last` reverses.
