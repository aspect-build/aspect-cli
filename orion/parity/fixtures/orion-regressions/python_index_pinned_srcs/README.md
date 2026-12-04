# A pinned `py_library` provides only the modules of the files it lists

`lib`'s `srcs` is marked `# keep` and lists only `a.py`; `app` imports
`lib.b`. Gazelle indexes the merged rule, whose `srcs` lacks `b.py`, so
nothing provides `lib.b` and, with import validation off, `app` gets no dep.
