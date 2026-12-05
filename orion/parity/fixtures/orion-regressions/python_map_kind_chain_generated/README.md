# Generated Python rules two `map_kind` steps down a chain

The root maps `py_library` to `my_py` and `my_py` to `my_py2`, and `b/m.py`
imports `a.lib`. Gazelle v2's meta-resolver hands a generated rule to the
language that generated it, and Python indexes and resolves it whatever its
kind, so `//b` depends on `//a`. Orion does the same.
