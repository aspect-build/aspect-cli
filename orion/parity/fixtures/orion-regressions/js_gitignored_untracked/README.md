# An untracked file a .gitignore matches is left out in a git work tree

The tree of `js_gitignored_tracked`, a git work tree, with no file `.gitignore`
matches tracked (`gitTracked.txt` is empty): the walk leaves out `env/`,
`kept.gen.ts` and `other.gen.ts`, and both aspect-gazelle and Orion report the
three imports as unknown dependencies, under `warn`. Settled by the reference:
the boundary of `js_gitignored_tracked`.
