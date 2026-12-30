# aspect-gazelle logs a malformed resolve directive

Gazelle v1's `resolve.Configurer` logs a `resolve` directive it cannot
parse and goes on, even under `-strict`; aspect-gazelle runs that core, so
the run still generates the `ts_project` and exits 0.
