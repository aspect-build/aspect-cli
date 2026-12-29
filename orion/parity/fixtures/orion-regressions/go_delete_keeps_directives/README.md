# A deleted statement keeps its directives

Gazelle 2.0.0-beta.3 keeps the directive comments before or after a statement
it deletes in the statement's place, as they still apply to the file, and
drops its other comments. In `a/`, the `go_library` whose only source is gone
is deleted; in `b/`, the load nothing uses any more is. Each leaves its
`# gazelle:exclude` line behind.
