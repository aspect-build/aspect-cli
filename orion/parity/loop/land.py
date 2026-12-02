"""The git side of the agent loop: syncing the lander checkout, landing a fix
branch on the target branch, and publishing state changes.

Everything runs in the lander checkout (the supervisor's own `aspect worktree`
slot) on a local branch, `orion-land` by default, created with `--no-track`.
That branch is reset to the remote target before each use, so the fix branch
itself, still checked out in its agent's slot, is never moved.

Every push is `git push <remote> HEAD:refs/heads/<target>`: an explicit
refspec, never forced, after checking with `git branch --show-current` that the
checkout is on the land branch and that the land branch is not the target,
`main`, `master` or a release branch. A push the remote rejects because the
target moved is retried from a fresh fetch, up to `retries` times; a land
re-runs its checks on each retry, since the base changed.
"""

import json
import os
import subprocess

import checks as checks_mod
import looplib

PROTECTED = ("main", "master")


class Git:
    """Runs git in one checkout."""

    def __init__(self, root):
        self.root = root

    def run(self, *args, check=True, env=None):
        p = subprocess.run(
            ["git", *args],
            cwd=self.root,
            capture_output=True,
            text=True,
            env=None if env is None else dict(os.environ, **env),
        )
        if check and p.returncode != 0:
            raise looplib.LoopError("git %s failed: %s" % (" ".join(args), (p.stderr or p.stdout).strip()))
        return p

    def out(self, *args):
        return self.run(*args).stdout.strip()

    def ok(self, *args):
        return self.run(*args, check=False).returncode == 0

    def show(self, rev, path):
        p = self.run("show", "%s:%s" % (rev, path), check=False)
        return p.stdout if p.returncode == 0 else None


class Lander:
    """Lands branches and publishes state for one lander checkout."""

    def __init__(self, root, remote="origin", target="orion", land_branch="orion-land", retries=3, checks=None):
        self.git = Git(root)
        self.root = root
        self.remote = remote
        self.target = target
        self.land_branch = land_branch
        self.retries = retries
        self.checks = checks or checks_mod.Checks()
        self.tracking = "refs/remotes/%s/%s" % (remote, target)
        bad = (target,) + PROTECTED
        if land_branch in bad or land_branch.startswith("release"):
            raise looplib.LoopError("refusing to use %r as the land branch" % land_branch)

    # Primitives.

    def fetch(self):
        self.git.run("fetch", "--quiet", self.remote, "+refs/heads/%s:%s" % (self.target, self.tracking))

    def ensure_clean(self):
        dirty = self.git.out("status", "--porcelain")
        if dirty:
            raise looplib.LoopError("the lander checkout %s has local changes:\n%s" % (self.root, dirty))

    def reset_to(self, rev):
        """Points the land branch at `rev`, checks it out, and drops any upstream
        it has, which `checkout -B --no-track` keeps."""
        self.git.run("checkout", "--quiet", "-B", self.land_branch, "--no-track", rev)
        if self.git.ok("rev-parse", "--abbrev-ref", "%s@{upstream}" % self.land_branch):
            self.git.run("branch", "--unset-upstream", self.land_branch)

    def sync(self):
        """Fetches the target and resets the land branch to it; returns its sha."""
        self.ensure_clean()
        self.fetch()
        self.reset_to(self.tracking)
        return self.git.out("rev-parse", "HEAD")

    def rebasing(self):
        return any(
            os.path.exists(os.path.join(self.root, self.git.out("rev-parse", "--git-path", d)))
            for d in ("rebase-merge", "rebase-apply")
        )

    def check_branch(self):
        """Refuses unless the checkout is on the land branch, with no upstream."""
        current = self.git.out("branch", "--show-current")
        if current != self.land_branch:
            raise looplib.LoopError("on branch %r, expected %r" % (current, self.land_branch))
        upstream = self.git.run("rev-parse", "--abbrev-ref", "@{upstream}", check=False)
        if upstream.returncode == 0:
            raise looplib.LoopError("%s tracks %s; the land branch must have no upstream" % (current, upstream.stdout.strip()))

    def commit(self, paths, message):
        """Commits `paths`, those of them that exist or are tracked, and reports
        whether there was anything to commit."""
        self.check_branch()
        paths = [
            p for p in paths if os.path.exists(os.path.join(self.root, p)) or self.git.ok("ls-files", "--error-unmatch", "--", p)
        ]
        if not paths:
            return False
        self.git.run("add", "--", *paths)
        if self.git.ok("diff", "--cached", "--quiet"):
            return False
        self.git.run("commit", "--quiet", "-m", message)
        return True

    def push(self):
        """Pushes HEAD to the target. Returns True when pushed, False when the
        target moved (HEAD no longer descends from it), and raises otherwise."""
        self.check_branch()
        p = self.git.run("push", "--quiet", self.remote, "HEAD:refs/heads/%s" % self.target, check=False)
        if p.returncode == 0:
            self.git.run("update-ref", self.tracking, "HEAD")
            return True
        self.fetch()
        if self.git.ok("merge-base", "--is-ancestor", self.tracking, "HEAD"):
            raise looplib.LoopError("push to %s failed: %s" % (self.target, p.stderr.strip()))
        return False

    def read_state(self):
        return looplib.load_state(os.path.join(self.root, looplib.STATE))

    def write_state(self, state):
        looplib.write_json(os.path.join(self.root, looplib.STATE), state)

    # Publishing state.

    def publish(self, mutate, message, extra_paths=()):
        """Applies `mutate(state)` to the target's state and pushes it as one
        commit, retrying on a moved target. `mutate` may write `extra_paths`
        (relative to the checkout) and returns a value passed back to the
        caller. Returns (value, pushed sha)."""
        for _ in range(self.retries + 1):
            self.sync()
            state = self.read_state()
            value = mutate(state)
            self.write_state(state)
            self.commit([looplib.STATE, *extra_paths], message)
            if self.push():
                return value, self.git.out("rev-parse", "HEAD")
        raise looplib.LoopError("%s kept moving; gave up after %d retries" % (self.target, self.retries))

    # Landing.

    def _rebase(self):
        """Rebases the land branch onto the target, resolving conflicts in the
        bookkeeping files to the target's side. Returns the paths of any other
        conflict, after aborting the rebase."""
        p = self.git.run("rebase", "--quiet", self.tracking, check=False)
        while p.returncode != 0:
            conflicted = self.git.out("diff", "--name-only", "--diff-filter=U").splitlines()
            if not conflicted:
                self.git.run("rebase", "--abort", check=False)
                raise looplib.LoopError("rebase failed: %s" % (p.stderr or p.stdout).strip())
            other = [c for c in conflicted if c not in looplib.BOOKKEEPING]
            if other:
                self.git.run("rebase", "--abort")
                return other
            for path in conflicted:
                if not self.git.ok("checkout", "--ours", "--", path):
                    self.git.run("rm", "--quiet", "--", path)
                    continue
                self.git.run("add", "--", path)
            if self.git.ok("diff", "--cached", "--quiet"):
                p = self.git.run("rebase", "--skip", check=False)
            else:
                p = self.git.run("rebase", "--continue", check=False, env={"GIT_EDITOR": "true"})
        return []

    def _lint_commits(self, base):
        """Commit-message problems on the rebased branch: Claude attribution,
        upstream issue references and em dashes."""
        problems = []
        for sha in self.git.out("rev-list", "--reverse", "%s..HEAD" % base).splitlines():
            msg = self.git.out("log", "-1", "--format=%B", sha)
            low = msg.lower()
            if "co-authored-by: claude" in low or "generated with [claude code]" in low:
                problems.append("%s: Claude attribution" % sha[:12])
            refs = looplib.issue_references(msg)
            if refs:
                problems.append("%s: issue references %s" % (sha[:12], ", ".join(refs)))
            if looplib.EM_DASH in msg:
                problems.append("%s: em dash" % sha[:12])
        return problems

    def _settled_cases(self, base):
        """The hand-authored cases whose fixture files the branch changes, as
        (case id, fixture directory relative to the checkout)."""
        changed = self.git.out("diff", "--name-only", "%s..HEAD" % base).splitlines()
        corpus = _json_or(self.git.show("HEAD", looplib.CORPUS), {"cases": []})
        out = []
        for c in corpus["cases"]:
            fixture = c.get("source", {}).get("fixture")
            if c["id"].split("/", 1)[0] != looplib.HAND_AUTHORED_SUITE or not fixture:
                continue
            fdir = "orion/parity/" + fixture
            if any(p.startswith(fdir + "/") for p in changed):
                out.append((c["id"], fdir))
        return out

    def _check_settled(self, base):
        """Re-settles every hand-authored case the branch changes and reports
        each whose committed expected output is not the reference's, so no
        expected file is written by hand. Leaves the fixtures as committed."""
        problems = []
        for cid, fdir in self._settled_cases(base):
            code_file = os.path.join(self.root, fdir, "expectedExitCode.txt")
            expect = 0
            if os.path.exists(code_file):
                with open(code_file) as f:
                    expect = int(f.read().strip() or 0)
            ok, log = self.checks.settle(self.root, cid, expect)
            if not ok:
                problems.append({"id": cid, "problem": "settle failed", "tail": checks_mod.tail(log)})
            else:
                drift = sorted(
                    self.git.out("diff", "--name-only", "HEAD", "--", fdir).splitlines()
                    + self.git.out("ls-files", "--others", "--exclude-standard", "--", fdir).splitlines()
                )
                if drift:
                    problems.append({"id": cid, "problem": "expected output is not the reference's", "files": drift})
            self.git.run("checkout", "HEAD", "--", fdir)
            self.git.run("clean", "-fdq", "--", fdir)
        return problems

    def _restore_bookkeeping(self):
        for path in looplib.BOOKKEEPING:
            if self.git.show(self.tracking, path) is not None:
                self.git.run("checkout", self.tracking, "--", path)
            elif os.path.exists(os.path.join(self.root, path)):
                self.git.run("rm", "--quiet", "-f", "--", path)

    def land(self, branch, before_doc=None, group_ids=()):
        """Lands `branch` on the target and returns the result document, whose
        `status` is `landed` or the reason for refusing (README.md lists them).

        Each try fetches the target, points the land branch at `branch` and
        rebases it onto the target, resolving conflicts in the bookkeeping files
        to the target's side; any other conflict refuses. It refuses an empty
        branch and commit messages with Claude attribution, upstream issue
        references or em dashes. It then restores the bookkeeping files to the
        target's, scores the result, and refuses if a case the target records as
        passing does not pass (tier 2's only for the repositories the score
        ran), or if a hand-authored case the branch changes has
        expected output other than what the pinned reference produces (it
        re-settles each). Otherwise it regenerates the ratchet files, runs
        `orion/ci.sh`, records an attempt for each of `group_ids` in the state,
        with progress judged against `before_doc` (the groups document they were
        picked from), commits the bookkeeping and pushes. A push rejected because
        the target moved starts the next try, up to `retries` retries. Whatever
        the outcome, the land branch ends reset to the target, the checkout
        clean."""
        self.ensure_clean()
        groups = [looplib.find_group(before_doc, g) for g in group_ids] if group_ids else []
        if not self.git.ok("rev-parse", "--verify", "--quiet", "refs/heads/%s" % branch):
            raise looplib.LoopError("no local branch %r" % branch)
        result = {"branch": branch, "groups": {}}
        try:
            for attempt in range(1, self.retries + 2):
                result["attempts"] = attempt
                self.fetch()
                base = self.git.out("rev-parse", self.tracking)
                result["base"] = base
                self.reset_to("refs/heads/%s" % branch)
                conflicts = self._rebase()
                if conflicts:
                    return dict(result, status="conflict", conflicts=conflicts)
                if self.git.out("rev-list", "--count", "%s..HEAD" % base) == "0":
                    return dict(result, status="empty")
                problems = self._lint_commits(base)
                if problems:
                    return dict(result, status="rejected-commits", problems=problems)
                fix_tip = self.git.out("rev-parse", "HEAD")
                self._restore_bookkeeping()

                after = self.checks.score(self.root, fix_tip, out=checks_mod.LANDED_JSON)
                passing = looplib.base_passing(
                    _json_or(self.git.show(base, looplib.SCOREBOARD), {}),
                    self.git.show(base, looplib.PASSING) or "",
                    _json_or(self.git.show(base, looplib.TIER2_SCOREBOARD), {}),
                    after.get("tier2_repos", []),
                )
                regressed = looplib.regressions(passing, after)
                if regressed:
                    return dict(result, status="regressed", regressions=regressed)
                unsettled = self._check_settled(base)
                if unsettled:
                    return dict(result, status="unsettled", problems=unsettled)
                self.checks.update_ratchets(self.root)
                ok, log = self.checks.ci(self.root)
                if not ok:
                    return dict(result, status="ci-failed", log=log, tail=checks_mod.tail(log))

                state = self.read_state()
                for g in groups:
                    p = looplib.progress(g, after)
                    e = looplib.record_attempt(
                        state, g, "landed" if p["fixed"] else "landed-no-progress",
                        bool(p["fixed"]), branch, fix_tip, p["members"],
                    )
                    result["groups"][g["id"]] = {
                        "fixed": p["fixed"],
                        "before": p["before"],
                        "after": p["after"],
                        "no_progress": e["no_progress"],
                        "to_park": e["no_progress"] >= looplib.PARK_AFTER,
                    }
                self.write_state(state)
                self.commit(
                    list(looplib.BOOKKEEPING),
                    "chore(orion): record parity after %s\n\nScoreboards, formatter ratchet and loop state at %s."
                    % (branch, fix_tip[:12]),
                )
                if self.push():
                    result["improvements"] = looplib.improvements(before_doc, after) if before_doc else []
                    result["groups_json"] = os.path.join(self.root, checks_mod.LANDED_JSON)
                    return dict(result, status="landed", commit=self.git.out("rev-parse", "HEAD"))
            return dict(result, status="push-failed")
        finally:
            if self.rebasing():
                self.git.run("rebase", "--abort", check=False)
            self.git.run("reset", "--quiet", "--hard", check=False)
            self.reset_to(self.tracking)


def _json_or(text, default):
    return json.loads(text) if text else default
