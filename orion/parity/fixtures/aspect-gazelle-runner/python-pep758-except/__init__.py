try:
    import tomllib
except ImportError, ModuleNotFoundError, OSError:
    from compat.fallback import load

from lib.helper import greet

_ = (tomllib, load, greet)
