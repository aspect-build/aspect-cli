#!/usr/bin/env python3
"""The deterministic commands of Orion's agent loop, for the supervising session.

Run with `python3 -I orion/parity/loop/loop.py <command>` from the lander
checkout (the supervisor's own `aspect worktree` slot); `README.md` walks
through one tick. Every command prints one JSON document on stdout, except
`brief --text` and `bounded`. Exit codes: 0 done, 2 error, 3 `land` refused the
branch, 4 `land` could not push, 124 `bounded` timed out.

    sync     fetch the target and reset the land branch to it
    score    run tier 1, tier 2 and the formatter corpus; write the groups document
    pick     the next groups to attempt
    brief    render the fix brief of a group, or the review brief of a branch
    scan     scan a branch's added lines for corpus tokens and em dashes
    land     rebase a fix branch, run the checks and ratchet, push, record state
    record   record an attempt that ended without landing, and publish it
    park     write a group's parked analysis, mark it parked, and publish it
    bounded  run a command in the foreground with a time bound
"""

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import briefs  # noqa: E402
import checks  # noqa: E402
import land  # noqa: E402
import looplib  # noqa: E402

OUTCOMES = ("rejected", "regressed", "conflict", "ci-failed", "rejected-commits", "no-fix", "stalled")


def emit(value):
    print(json.dumps(value, indent=2, sort_keys=True))


def toplevel():
    return land.Git(os.getcwd()).out("rev-parse", "--show-toplevel")


def main_clone(root):
    common = land.Git(root).out("rev-parse", "--path-format=absolute", "--git-common-dir")
    return os.path.dirname(common.rstrip("/"))


def lander(args, checks_obj=None):
    return land.Lander(
        args.root,
        remote=args.remote,
        target=args.target,
        land_branch=args.land_branch,
        retries=args.retries,
        checks=checks_obj,
    )


def make_checks(args):
    return checks.Checks(
        engine=args.engine, score_timeout=args.score_timeout, ci_timeout=args.ci_timeout, tier2=args.tier2
    )


def groups_path(args):
    return args.groups or os.path.join(args.root, checks.GROUPS_JSON)


def state_path(args):
    return args.state or os.path.join(args.root, looplib.STATE)


def cmd_sync(args):
    emit({"commit": lander(args).sync(), "branch": args.land_branch})


def cmd_score(args):
    commit = land.Git(args.root).out("rev-parse", "HEAD")
    doc = make_checks(args).score(args.root, commit)
    areas = {}
    for g in doc["groups"]:
        areas[g["area"]] = areas.get(g["area"], 0) + 1
    failing = sum(1 for c in doc["cases"].values() if c["status"] != "pass")
    tiers = {}
    for c in doc["cases"].values():
        key = str(c.get("tier", 1))
        tiers.setdefault(key, {"cases": 0, "failing": 0, "holdout_failing": 0})
        tiers[key]["cases"] += 1
        if c["status"] != "pass":
            tiers[key]["failing"] += 1
            tiers[key]["holdout_failing"] += int(bool(c.get("holdout")))
    emit(
        {
            "commit": commit,
            "engine": doc["engine"],
            "groups_json": os.path.join(args.root, checks.GROUPS_JSON),
            "groups": len(doc["groups"]),
            "groups_by_area": areas,
            "cases": len(doc["cases"]),
            "failing": failing,
            "by_tier": tiers,
        }
    )


def cmd_pick(args):
    doc = looplib.load_json(groups_path(args))
    state = looplib.load_state(state_path(args))
    emit(looplib.pick(doc, state, args.n, window=args.window, exclude=args.exclude))


def cmd_brief(args):
    doc = looplib.load_json(groups_path(args))
    agents_md = os.path.expanduser(args.agents_md)
    repo = main_clone(args.root)
    if args.kind == "fix":
        state = looplib.load_state(state_path(args))
        out = briefs.fix_brief(doc, state, args.group, args.session, repo, agents_md, base=args.base)
    else:
        if not args.branch:
            raise looplib.LoopError("brief review needs --branch")
        out = briefs.review_brief(doc, args.group, args.branch, run_scan(args, doc), repo, agents_md, base=args.base)
    if args.text:
        sys.stdout.write(out["brief"])
    else:
        emit(out)


def run_scan(args, doc):
    git = land.Git(args.root)
    diff = git.out("diff", "-U0", "--no-color", "--no-ext-diff", "%s...%s" % (args.base, args.branch))
    corpus = looplib.load_json(os.path.join(args.root, "orion/parity/corpus.json"))
    repos_path = os.path.join(args.root, "orion/parity/repos.json")
    repos = looplib.load_json(repos_path) if os.path.exists(repos_path) else None
    return briefs.scan(diff, briefs.corpus_tokens(corpus, repos, doc, looplib.find_group(doc, args.group)))


def cmd_scan(args):
    emit(run_scan(args, looplib.load_json(groups_path(args))))


def cmd_land(args):
    before = looplib.load_json(args.before) if args.before else None
    if args.group and not before:
        raise looplib.LoopError("--group needs --before, the groups document the group was picked from")
    result = lander(args, make_checks(args)).land(args.branch, before, args.group)
    emit(result)
    return {"landed": 0, "push-failed": 4}.get(result["status"], 3)


def cmd_record(args):
    doc = looplib.load_json(groups_path(args))
    group = looplib.find_group(doc, args.group)

    def mutate(state):
        e = looplib.record_attempt(state, group, args.outcome, False, args.branch or "", "")
        return dict(e)

    entry, sha = lander(args).publish(mutate, "chore(orion): record a %s attempt on failure group %s" % (args.outcome, args.group))
    emit({"group": args.group, "commit": sha, "entry": entry, "to_park": entry["no_progress"] >= looplib.PARK_AFTER})


def cmd_park(args):
    doc = looplib.load_json(groups_path(args))
    group = looplib.find_group(doc, args.group)
    with open(args.analysis) as f:
        analysis = f.read()
    looplib.check_text("analysis", analysis)
    rel = "%s/%s.md" % (looplib.PARKED_DIR, args.group)

    def mutate(state):
        text = looplib.parked_markdown(group, looplib.entry_for(state, group), analysis)
        path = os.path.join(args.root, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(text)
        return dict(looplib.mark_parked(state, group, rel))

    entry, sha = lander(args).publish(mutate, "chore(orion): park failure group %s" % args.group, extra_paths=[rel])
    emit({"group": args.group, "commit": sha, "analysis": rel, "entry": entry})


def cmd_bounded(args):
    cmd = args.cmd[1:] if args.cmd[:1] == ["--"] else args.cmd
    if not cmd:
        raise looplib.LoopError("bounded needs a command after --")
    try:
        return checks.run_bounded(cmd, os.getcwd(), args.timeout)
    except checks.Timeout as e:
        print("bounded: %s" % e, file=sys.stderr)
        return 124


def parser():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="command", required=True)

    def common(sp, git=False, run=False, files=False):
        sp.add_argument("--root", default=None, help="the lander checkout (default: this checkout)")
        if git:
            sp.add_argument("--remote", default="origin")
            sp.add_argument("--target", default="orion", help="the branch fixes land on")
            sp.add_argument("--land-branch", default="orion-land")
            sp.add_argument("--retries", type=int, default=3, help="pushes retried when the target moved")
        if run:
            sp.add_argument(
                "--engine", default=None, help="sets ORION_PARITY_ENGINE for every run (default: the branch's engine)"
            )
            sp.add_argument("--score-timeout", type=int, default=1200, help="seconds per scoring command")
            sp.add_argument("--ci-timeout", type=int, default=2400, help="seconds for orion/ci.sh")
            sp.add_argument(
                "--tier2",
                choices=checks.TIER2_CHOICES,
                default="pr",
                help="tier-2 repositories scored: the PR job's tiny and small ones (default), all, or none",
            )
        if files:
            sp.add_argument("--groups", default=None, help="groups document (default: the one score wrote)")
            sp.add_argument("--state", default=None, help="loop state (default: the checkout's)")

    sp = sub.add_parser("sync", help="fetch the target and reset the land branch to it")
    common(sp, git=True)
    sp.set_defaults(fn=cmd_sync)

    sp = sub.add_parser("score", help="score this checkout and write the groups document")
    common(sp, run=True)
    sp.set_defaults(fn=cmd_score)

    sp = sub.add_parser("pick", help="the next groups to attempt")
    common(sp, files=True)
    sp.add_argument("-n", type=int, default=4, help="at most this many groups")
    sp.add_argument("--window", type=int, default=1, help="language areas to pick from; 0 for all")
    sp.add_argument("--exclude", action="append", default=[], help="a group in flight; repeatable")
    sp.set_defaults(fn=cmd_pick)

    sp = sub.add_parser("brief", help="render a fix or review brief")
    common(sp, files=True)
    sp.add_argument("kind", choices=("fix", "review"))
    sp.add_argument("--group", required=True)
    sp.add_argument("--branch", help="the fix branch (review)")
    sp.add_argument("--session", default="orion-loop", help="prefix of the fix agent's --agent-id")
    sp.add_argument("--agents-md", default="~/aspect/AGENTS.md")
    sp.add_argument("--base", default="origin/orion")
    sp.add_argument("--text", action="store_true", help="print only the brief")
    sp.set_defaults(fn=cmd_brief)

    sp = sub.add_parser("scan", help="scan a branch for corpus tokens and em dashes")
    common(sp, files=True)
    sp.add_argument("--group", required=True)
    sp.add_argument("--branch", required=True)
    sp.add_argument("--base", default="origin/orion")
    sp.set_defaults(fn=cmd_scan)

    sp = sub.add_parser("land", help="land a fix branch on the target")
    common(sp, git=True, run=True)
    sp.add_argument("--branch", required=True)
    sp.add_argument("--group", action="append", default=[], help="a group the branch fixes; repeatable")
    sp.add_argument("--before", help="the groups document the groups were picked from")
    sp.set_defaults(fn=cmd_land)

    sp = sub.add_parser("record", help="record an attempt that did not land")
    common(sp, git=True, files=True)
    sp.add_argument("--group", required=True)
    sp.add_argument("--outcome", required=True, choices=OUTCOMES)
    sp.add_argument("--branch")
    sp.set_defaults(fn=cmd_record)

    sp = sub.add_parser("park", help="park a group with an analysis")
    common(sp, git=True, files=True)
    sp.add_argument("--group", required=True)
    sp.add_argument("--analysis", required=True, help="a file holding the analysis, in Markdown")
    sp.set_defaults(fn=cmd_park)

    sp = sub.add_parser("bounded", help="run a command with a time bound")
    sp.add_argument("--timeout", type=int, required=True, help="seconds")
    sp.add_argument("cmd", nargs=argparse.REMAINDER)
    sp.set_defaults(fn=cmd_bounded)
    return p


def main(argv=None):
    args = parser().parse_args(argv)
    try:
        if getattr(args, "root", "unset") is None:
            args.root = toplevel()
        code = args.fn(args)
    except looplib.LoopError as e:
        emit({"status": "error", "error": str(e)})
        return 2
    return code or 0


if __name__ == "__main__":
    sys.exit(main())
