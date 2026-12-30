# An ambiguous Kotlin import with providers in non-ASCII packages

`café/` and `thé/` both provide package `x.lib`, so `app/Helper.kt`'s import
of `x.lib.Other` fails the run as ambiguous. aspect-gazelle names both rules
from Gazelle's label values, with the module name `m`, as `@m//café, @m//thé`,
although a label parser refuses both packages. The expected output is the
reference's.
