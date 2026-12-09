# The unresolved includes of every rule of a run are logged in one block

The tree of `cc_failing_errors_both`, under `cc_unresolved_deps error`
alone: the includes nothing provides, from every rule of every package, are
logged in one `Found N error(s):` block after everything else the run logs,
and the sources that fail to parse are not logged.
