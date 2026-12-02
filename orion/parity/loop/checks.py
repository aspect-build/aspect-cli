"""Running the parity suites for the agent loop, each with a time bound.

`Checks` is what `land` and `score` call; the tests substitute a fake with the
same three methods. Every command runs in its own process group, so a run that
exceeds its bound is killed together with its children (cargo, rustc, test
binaries), and its output goes to a log file under
`target/orion-parity/loop/logs/` of the checkout it runs in.
"""

import os
import shutil
import signal
import subprocess
import sys
import time

import looplib

LOG_DIR = "target/orion-parity/loop/logs"
GROUPS_JSON = "target/orion-parity/loop/groups.json"
LANDED_JSON = "target/orion-parity/loop/landed.json"
RESULTS_JSON = "target/orion-parity/loop/results.json"
TIER2_JSON = "target/orion-parity/loop/tier2.json"
BUILDFILE_JSON = "target/orion-parity/loop/buildfile.json"

# Which tier-2 repositories `score` runs: the PR job's selection (tiny and small,
# held-out ones left out), every repository, or none.
TIER2_SELECTIONS = {
    "pr": ["--size", "tiny,small", "--no-holdout"],
    "all": [],
}
TIER2_CHOICES = ("pr", "all", "none")

PARITY = ["cargo", "run", "--locked", "-q", "-p", "orion-parity", "--"]
ENGINE_ENV = "ORION_PARITY_ENGINE"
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

    The engine is the branch's single setting: `orion-parity` scores with
    `ORION_PARITY_ENGINE` when set, else its `engine::DEFAULT`, in `run`,
    `run --update-scoreboard` and `orion/ci.sh` alike. `engine`, when given,
    sets `ORION_PARITY_ENGINE` for every command these checks run.
    """

    def __init__(self, engine=None, score_timeout=1200, ci_timeout=2400, tier2="pr"):
        if tier2 not in TIER2_CHOICES:
            raise looplib.LoopError("tier2 must be one of %s, not %r" % (", ".join(TIER2_CHOICES), tier2))
        self.engine = engine
        self.score_timeout = score_timeout
        self.ci_timeout = ci_timeout
        self.tier2 = tier2

    def _env(self, **extra):
        env = dict(os.environ, **extra)
        if self.engine:
            env[ENGINE_ENV] = self.engine
        return env

    def _log(self, root, name):
        return os.path.join(root, LOG_DIR, name + ".log")

    def score(self, root, commit, out=GROUPS_JSON):
        """Runs tier 1, the selected tier-2 repositories (`tier2`) and the
        formatter corpus in `root` and returns the groups document for `commit`,
        also written to `out` (relative to `root`). Each case's expected and
        actual output is kept beside it, in `<out minus .json>-output/` (tier 2's
        in `-output-tier2/`), and failing parity cases carry their diffs."""
        results = os.path.join(root, RESULTS_JSON)
        buildfile = os.path.join(root, BUILDFILE_JSON)
        keep = os.path.join(root, os.path.splitext(out)[0] + "-output")
        for p in (results, buildfile):
            if os.path.exists(p):
                os.remove(p)
        if os.path.exists(keep):
            shutil.rmtree(keep)
        log = self._log(root, "parity-run")
        code = run_bounded(
            PARITY + ["--results", results, "run", "--keep-output", keep], root, self.score_timeout, log, env=self._env()
        )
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
        tier2 = self.score_tier2(root, keep + "-tier2")
        env = self._env(ORION_BUILDFILE_RESULTS=buildfile)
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
            output_dir=keep,
            tier2=tier2,
        )
        looplib.write_json(os.path.join(root, out), doc)
        return doc

    def score_tier2(self, root, keep):
        """Fetches and runs the selected tier-2 repositories in `root`, each
        command bounded by `score_timeout`, and returns the `tier2` argument of
        `looplib.groups_document`, or None when the selection is `none`."""
        if self.tier2 == "none":
            return None
        sel = TIER2_SELECTIONS[self.tier2]
        results = os.path.join(root, TIER2_JSON)
        if os.path.exists(results):
            os.remove(results)
        if os.path.exists(keep):
            shutil.rmtree(keep)
        log = self._log(root, "tier2-fetch")
        code = run_bounded(PARITY + ["tier2", "fetch"] + sel, root, self.score_timeout, log, env=self._env())
        if code != 0:
            raise looplib.LoopError("orion-parity tier2 fetch failed (exit %d):\n%s" % (code, tail(log)))
        log = self._log(root, "tier2-run")
        code = run_bounded(
            PARITY + ["--results", results, "tier2", "run", "--keep-output", keep] + sel,
            root,
            self.score_timeout,
            log,
            env=self._env(),
        )
        if not os.path.exists(results):
            raise looplib.LoopError("orion-parity tier2 run wrote no results (exit %d):\n%s" % (code, tail(log)))
        log = self._log(root, "tier2-groups")
        groups_out = os.path.join(root, LOG_DIR, "tier2-groups.json")
        code = run_bounded(
            PARITY + ["--results", results, "groups", "--json", "--limit", "0", "--by", ",".join(looplib.PARITY_DIMS)],
            root,
            self.score_timeout,
            log,
            stdout_path=groups_out,
        )
        if code != 0:
            raise looplib.LoopError("orion-parity groups failed on tier 2 (exit %d):\n%s" % (code, tail(log)))
        repos_path = os.path.join(root, "orion/parity/repos.json")
        return {
            "results": looplib.load_json(results),
            "groups": looplib.load_json(groups_out),
            "meta": looplib.tier2_meta(
                looplib.load_json(os.path.join(root, "orion/parity/tier2/cases.json")),
                looplib.load_json(repos_path) if os.path.exists(repos_path) else None,
            ),
            "repos": looplib.tier2_selected(
                looplib.load_json(repos_path) if os.path.exists(repos_path) else None, self.tier2
            ),
            "output_dir": keep,
        }

    def ci(self, root):
        """Runs `orion/ci.sh` in `root`; returns (passed, log path)."""
        log = self._log(root, "ci")
        code = run_bounded(["orion/ci.sh"], root, self.ci_timeout, log, env=self._env())
        return code == 0, log

    def settle(self, root, case_id, expect_exit_code):
        """Re-settles hand-authored case `case_id` in `root` with the pinned
        reference (`orion-parity settle`); returns (succeeded, log path). The
        caller compares the fixture with what was committed."""
        log = self._log(root, "settle")
        code = run_bounded(
            PARITY + ["settle", "--case", case_id, "--expect-exit-code", str(expect_exit_code)],
            root,
            self.score_timeout,
            log,
            env=self._env(),
        )
        return code == 0, log

    def update_ratchets(self, root):
        """Rewrites `scoreboard.json`, `passing.txt` and, for the selected tier-2
        repositories (`tier2`), `tier2/scoreboard.json` in `root` from fresh runs;
        a tier-2 update leaves the other repositories' cases as they were."""
        log = self._log(root, "update-scoreboard")
        code = run_bounded(PARITY + ["run", "--update-scoreboard"], root, self.score_timeout, log, env=self._env())
        if code != 0:
            raise looplib.LoopError("run --update-scoreboard failed (exit %d):\n%s" % (code, tail(log)))
        env = self._env(ORION_UPDATE_PASSING="1")
        env.pop("ORION_BUILDFILE_SETS", None)
        log = self._log(root, "update-passing")
        code = run_bounded(FORMATTER_TEST, root, self.score_timeout, log, env=env)
        if code != 0:
            raise looplib.LoopError("ORION_UPDATE_PASSING=1 formatter test failed (exit %d):\n%s" % (code, tail(log)))

        if self.tier2 != "none":
            log = self._log(root, "update-tier2-scoreboard")
            code = run_bounded(
                PARITY + ["--results", os.path.join(root, TIER2_JSON), "tier2", "run", "--update-scoreboard"]
                + TIER2_SELECTIONS[self.tier2],
                root,
                self.score_timeout,
                log,
                env=self._env(),
            )
            if code != 0:
                raise looplib.LoopError("tier2 run --update-scoreboard failed (exit %d):\n%s" % (code, tail(log)))


if __name__ == "__main__":
    sys.exit("checks.py is a library; run loop.py")
