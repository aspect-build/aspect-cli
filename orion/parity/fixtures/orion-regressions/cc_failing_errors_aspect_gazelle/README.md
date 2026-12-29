# Under aspect-gazelle, a collected cc error stops the run before it writes

The pinned aspect-gazelle prebuilt runs gazelle_cc on Gazelle's v1 core, whose
fix-update calls each language's `AfterResolvingDeps` right after it resolves
dependencies and before it writes any BUILD file. gazelle_cc's logs the errors it
collected under `cc_unresolved_deps error` (`Found N error(s):`, then each) and
calls `os.Exit(1)` there, so the run writes nothing: `a` and `b` get no BUILD
file. Gazelle v2 calls the hook after it writes, so the same tree under
`gazelle-v2` writes both (`cc_failing_errors_unresolved_only`).
