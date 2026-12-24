#!/usr/bin/env python3
"""Whether CI already verified the exact tree a release tag points at.

The release workflow's verify job rebuilt the workspace with fat LTO, ran
the release-profile tests and every doc example — the same commands CI
had just run on the release branch for the same code, and half an hour
in front of the publish chain. When CI's run for this tree succeeded,
including the release-profile test job that only runs on release
branches, that answer is carried; otherwise verify runs everything.

The tree, not the commit: a tag on a merge commit carries the release
branch's tree unchanged, and CI ran on the branch head. Candidates are
HEAD and those of its parents whose tree is identical.

macOS: no job of ci.yml or of the release runs there, so nothing here can
make up for a missing answer. The macOS jobs run on a Mac of our own and
post their result on the commit as the status `mac-checks`. Without a
success for this tree this script fails, and with it the release and the
Docker image, before anything is published. Only a status by STATUS_BY
counts: every workflow of this repository could write one with its own
token. Run the checks on the commit, then re-run the failed job.

Prints `proven=true|false` and `why=...` lines for $GITHUB_OUTPUT.
Needs GITHUB_REPOSITORY and GH_TOKEN (actions: read, statuses: read).
"""

import json
import os
import subprocess
import sys
import urllib.request

CI_WORKFLOW = ".github/workflows/ci.yml"
REQUIRED_JOBS = ("test (release profile, Linux)",)
MAC_STATUS = "mac-checks"
STATUS_BY = "doracawl"


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True).stdout.strip()


def api(path):
    req = urllib.request.Request(
        f"https://api.github.com/repos/{os.environ['GITHUB_REPOSITORY']}/{path}",
        headers={"Authorization": f"Bearer {os.environ['GH_TOKEN']}",
                 "Accept": "application/vnd.github+json"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


def candidates():
    tree = git("rev-parse", "HEAD^{tree}")
    parents = git("rev-list", "--parents", "-n", "1", "HEAD").split()[1:]
    return [git("rev-parse", "HEAD")] + [p for p in parents
                                         if git("rev-parse", f"{p}^{{tree}}") == tree]


def verdict_for(sha):
    runs = [r for r in api(f"actions/runs?head_sha={sha}&per_page=50")["workflow_runs"]
            if r.get("path") == CI_WORKFLOW and r.get("status") == "completed"]
    if not runs:
        return None
    run = max(runs, key=lambda r: (r.get("run_attempt", 1), r.get("updated_at", "")))
    if run.get("conclusion") != "success":
        return False, f"CI run {run['id']} on {sha[:9]} concluded {run.get('conclusion')}"
    jobs, page = {}, 1
    while True:
        batch = api(f"actions/runs/{run['id']}/jobs?per_page=100&page={page}")["jobs"]
        jobs.update({j["name"]: j.get("conclusion") for j in batch})
        if len(batch) < 100:
            break
        page += 1
    missing = [j for j in REQUIRED_JOBS if jobs.get(j) != "success"]
    if missing:
        return False, f"CI run {run['id']} on {sha[:9]} did not pass {missing}"
    return True, f"CI run {run['id']} passed on {sha[:9]}, same tree"


def mac_verdict(shas):
    """`(ok, why)` from the newest `mac-checks` status by STATUS_BY of the
    first commit that has one."""
    for sha in shas:
        # newest first; the combined endpoint would mix in other contexts
        for s in api(f"commits/{sha}/statuses?per_page=100"):
            if s["context"] == MAC_STATUS and (s.get("creator") or {}).get("login") == STATUS_BY:
                return s["state"] == "success", f"{MAC_STATUS} on {sha[:9]}: {s['state']}, {s.get('description')}"
    return False, f"no {MAC_STATUS} status by {STATUS_BY} on {', '.join(s[:9] for s in shas)}"


def main():
    shas = candidates()
    ok, why = mac_verdict(shas)
    if not ok:
        sys.exit(f"::error::macOS is not verified for this tree: {why}")
    print(why, file=sys.stderr)
    why = "no finished CI run for this tree"
    for sha in shas:
        v = verdict_for(sha)
        if v is None:
            continue
        ok, why = v
        if ok:
            print(f"proven=true\nwhy={why}")
            return
    print(f"proven=false\nwhy={why}")


if __name__ == "__main__":
    main()
