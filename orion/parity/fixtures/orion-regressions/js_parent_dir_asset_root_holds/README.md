# An asset of the package above that its rule holds

The root's `main.ts` imports `./shared/s.svg`, from a subdirectory with no BUILD
file, so Orion collects it into `//:root`'s `assets`, and `app`'s import of
`../shared/s.svg` resolves to `//:root`. A known difference (docs/orion/plan.md,
Known differences): aspect-gazelle collects nothing and gives both rules the raw
`//shared:s.svg`. The expected output is Orion's.
