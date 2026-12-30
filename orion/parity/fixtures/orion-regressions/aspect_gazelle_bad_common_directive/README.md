# aspect-gazelle logs a malformed common directive

aspect-gazelle's Gazelle v1 core logs a malformed `alias_kind` rather than
failing the run, which exits 0, and ignores the directory's common
directives after it: the `map_kind` on the next line does not map the
generated `ts_project`.
