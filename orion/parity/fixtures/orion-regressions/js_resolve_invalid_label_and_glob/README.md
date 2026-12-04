# js_resolve checks its label before its glob

Both halves of `[ //a:b:c` are invalid. aspect-gazelle parses the label
first, so the run fails and writes nothing; the invalid glob, which alone
is only printed, is never reached.
