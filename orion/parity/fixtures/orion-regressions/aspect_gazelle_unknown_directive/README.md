# aspect-gazelle logs an unknown directive

aspect-gazelle runs a Gazelle v1 core, which logs a directive no language
knows and goes on, failing only under `-strict`. The JS language alone does
not define `index`, so `# gazelle:index` is unknown here: the run reports it
and still generates the `ts_project`, exiting 0.
