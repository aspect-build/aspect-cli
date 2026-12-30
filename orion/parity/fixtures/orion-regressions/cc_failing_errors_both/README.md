# Every collected cc error of a run is logged in one block, at the end

Under `cc_parsing_errors error` and `cc_unresolved_deps error`, gazelle_cc
collects each source it cannot parse and each include nothing provides, and
logs them together in its `AfterResolvingDeps`: one `Found N error(s):` line,
then the parse errors in walk order (subdirectories first), then the
unresolved includes in the same order, rule by rule. Gazelle v2 calls it after
writing every BUILD file, so the block comes after everything else the run
logs, such as the unresolved include `d` reports under
`cc_unresolved_deps warn` while it resolves.
