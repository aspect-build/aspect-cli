# testdata below a BUILD file that does not parse

The root BUILD file does not parse. Gazelle's `GetDirInfo` fails for every
directory below a directory whose listing failed, so the Go language cannot
see that `a/testdata` holds files, and `a`'s `go_test` gets no
`data = glob(["testdata/**"])`.
