# Under aspect-gazelle, fix keeps a `# keep` that keeps nothing

`lib`'s `srcs` lists `lib.cc` twice, the first copy marked `# keep`, and the run
generates `lib.cc` anyway. Gazelle v2's `fix` command turns on
`-remove_noop_keep_comments`, which would drop the mark; aspect-gazelle's
runner, on Gazelle's v1 core, has no such option and never drops one, so its
merge keeps the marked copy and drops the plain one, which the generator also
lists.
