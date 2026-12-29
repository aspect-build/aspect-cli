# Under aspect-gazelle, a collected cc error stops a diff run before it prints

The tree of `cc_failing_errors_aspect_gazelle`, run with `-mode=diff`. gazelle_cc
logs the errors it collected and exits 1 in `AfterResolvingDeps`, which
aspect-gazelle's runner, on Gazelle's v1 core, calls before it emits, so the run
prints no diff, although `a` and `b` would each get a new BUILD file. Settled by
the reference.
