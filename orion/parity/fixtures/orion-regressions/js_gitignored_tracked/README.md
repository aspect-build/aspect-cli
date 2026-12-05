# A tracked file a .gitignore matches is kept

`.gitignore` leaves out `env/` and `*.gen.ts`, and git tracks `env/env.ts` and
`kept.gen.ts` (`gitTracked.txt`) but not `env/scratch.ts` or `other.gen.ts`. A
`.gitignore` applies only to files git does not track, so Orion lists the two
tracked files and `env/`, generates `//env` from `env.ts` alone, and gives
`//:root` `kept.gen.ts` and the dep on `//env`; `./other.gen` stays an unknown
dependency, under `warn`. aspect-gazelle leaves out tracked files too, so it
reports all three imports. A known difference (docs/orion/plan.md); the
expected output is Orion's. `js_gitignored_untracked`, the same tree with
neither file tracked, matches the reference.
