import os


def hello():
    return os.environ.get("GREETING", "hello")
