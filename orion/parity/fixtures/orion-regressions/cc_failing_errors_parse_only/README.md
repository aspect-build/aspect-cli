# The parse errors of every package of a run are logged in one block, at the end

The tree of `cc_failing_errors_both`, under `cc_parsing_errors error` alone:
the sources that fail to parse, collected while generating, are logged in one
`Found N error(s):` block after the unresolved includes the run logs as it
resolves, under the default `cc_unresolved_deps warn`.
