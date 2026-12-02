"""Running the parity suites for the agent loop, each with a time bound.

`Checks` is what `land` and `score` call; the tests substitute a fake with the
same three methods. Every command runs in its own process group, so a run that
exceeds its bound is killed together with its children (cargo, rustc, test
binaries), and its output goes to a log file under
`target/orion-parity/loop/logs/` of the checkout it runs in.
"""

import os
import signal
import subprocess
import sys
import time

import looplib

LOG_DIR = "target/orion-parity/loop/logs"
GROUPS_JSON = "target/orion-parity/loop/groups.json"
LANDED_JSON = "target/orion-parity/loop/landed.json"
RESULTS_JSON = "target/orion-parity/loop/results.json"
BUILDFILE_JSON = "target/orion-parity/loop/buildfile.json"

PARITY = ["cargo", "run", "--locked", "-q", "-p", "orion-parity", "--"]
FORMATTER_TEST = ["cargo", "test", "--locked", "-q", "-p", "bazel-starlark", "--test", "corpus"]


class Timeout(looplib.LoopError):
    pass


def run_bounded(cmd, cwd, timeout, log_path=None, env=None, stdout_path=None):
    """Runs `cmd` in `cwd` in a new process group and returns its exit code.

    Output goes to `log_path` when given, else to this process's stdout and
    stderr; with `stdout_path` too, stdout goes there and only stderr to the
    log. Past `timeout` seconds the whole group gets SIGTERM, then SIGKILL after
    10 seconds, and `Timeout` is raised.
    """
    files = []

    def open_for(path):
        os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
        f = open(path, "w")
        files.append(f)
        return f

    try:
        log = open_for(log_path) if log_path else None
        out = open_for(stdout_path) if stdout_path else log
        p = subprocess.Popen(
            cmd,
            cwd=cwd,
            env=env,
            stdout=out,
            stderr=log if log is not out else (subprocess.STDOUT if log else None),
            start_new_session=True,
        )
        try:
            return p.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            _kill_group(p)
            raise Timeout("%s exceeded %ds and was killed (log: %s)" % (" ".join(cmd), timeout, log_path or "-"))
    finally:
        for f in files:
            f.close()


def _kill_group(p):
    for sig, grace in ((signal.SIGTERM, 10), (signal.SIGKILL, 5)):
        try:
            os.killpg(p.pid, sig)
        except ProcessLookupError:
            return
        deadline = time.monotonic() + grace
        while time.monotonic() < deadline:
            if p.poll() is not None:
                return
            time.sleep(0.2)


def tail(path, lines=40):
    try:
        with open(path, errors="replace") as f:
            return "".join(f.readlines()[-lines:])
    except OSError:
        return ""


class Checks:
    """The real parity suites, run with cargo in a checkout.

    `engine` is passed to `orion-parity run` when set; otherwise its own default
    engine scores, the same one `orion/ci.sh` uses.
    """

    def __init__(self, engine=None, score_timeout=1200, ci_timeout=2400):
        self.engine = engine
        self.score_timeout = score_timeout
        self.ci_timeout = ci_timeout

    def _engine_args(self):
        return ["--engine", self.engine] if self.engine else []

    def _log(self, root, name):
        return os.path.join(root, LOG_DIR, name + ".log")

    def score(self, root, commit, out=GROUPS_JSON):
        """Runs tier 1 and the formatter corpus in `root` and returns the groups
        document for `commit`, also written to `out` (relative to `root`)."""
        results = os.path.join(root, RESULTS_JSON)
        buildfile = os.path.join(root, BUILDFILE_JSON)
        for p in (results, buildfile):
            if os.path.exists(p):
                os.remove(p)
        log = self._log(root, "parity-run")
        code = run_bounded(PARITY + ["--results", results, "run"] + self._engine_args(), root, self.score_timeout, log)
        if not os.path.exists(results):
            raise looplib.LoopError("orion-parity run wrote no results (exit %d):\n%s" % (code, tail(log)))
        log = self._log(root, "parity-groups")
        groups_out = os.path.join(root, LOG_DIR, "parity-groups.json")
        code = run_bounded(
            PARITY + ["--results", results, "groups", "--json", "--limit", "0", "--by", ",".join(looplib.PARITY_DIMS)],
            root,
            self.score_timeout,
            log,
            stdout_path=groups_out,
        )
        if code != 0:
            raise looplib.LoopError("orion-parity groups failed (exit %d):\n%s" % (code, tail(log)))
        groups_json = looplib.load_json(groups_out)
        env = dict(os.environ, ORION_BUILDFILE_RESULTS=buildfile)
        env.pop("ORION_UPDATE_PASSING", None)
        env.pop("ORION_BUILDFILE_SETS", None)
        log = self._log(root, "formatter")
        code = run_bounded(FORMATTER_TEST, root, self.score_timeout, log, env=env)
        if not os.path.exists(buildfile):
            raise looplib.LoopError("the formatter corpus test wrote no results (exit %d):\n%s" % (code, tail(log)))
        parity_results = looplib.load_json(results)
        doc = looplib.groups_document(
            commit,
            parity_results["engine"],
            parity_results,
            groups_json,
            looplib.load_json(os.path.join(root, "orion/parity/corpus.json")),
            looplib.load_json(buildfile),
            looplib.load_order(),
        )
        looplib.write_json(os.path.join(root, out), doc)
        return doc

    def ci(self, root):
        """Runs `orion/ci.sh` in `root`; returns (passed, log path)."""
        log = self._log(root, "ci")
        code = run_bounded(["orion/ci.sh"], root, self.ci_timeout, log)
        return code == 0, log

    def update_ratchets(self, root):
        """Rewrites `scoreboard.json` and `passing.txt` in `root` from fresh runs."""
        log = self._log(root, "update-scoreboard")
        code = run_bounded(
            PARITY + ["run", "--update-scoreboard"] + self._engine_args(), root, self.score_timeout, log
        )
        if code != 0:
            raise looplib.LoopError("run --update-scoreboard failed (exit %d):\n%s" % (code, tail(log)))
        env = dict(os.environ, ORION_UPDATE_PASSING="1")
        env.pop("ORION_BUILDFILE_SETS", None)
        log = self._log(root, "update-passing")
        code = run_bounded(FORMATTER_TEST, root, self.score_timeout, log, env=env)
        if code != 0:
            raise looplib.LoopError("ORION_UPDATE_PASSING=1 formatter test failed (exit %d):\n%s" % (code, tail(log)))


if __name__ == "__main__":
    sys.exit("checks.py is a library; run loop.py")
