#!/usr/bin/env python3
"""Whether a workflow may publish: every real publish asks this first.

A registry does not take a version back, so what is published must be the
tree a version tag names, and that tree must have passed the macOS checks
(see ci_verified_tree.py). A run started by hand on a branch satisfies
neither by itself; it fails here, before anything leaves the runner.

The tag is the ref the run was started on, or --tag where a workflow takes
the tag as an input. The tag is looked up on GitHub, not in the checkout.

--or-prefix P   also accept tags `P<version>` (the Java client's `java-v`)
--binaries      also require that a Release run built every binary of the
                tag, for a publisher started outside that run

Needs GITHUB_REPOSITORY and GH_TOKEN (contents: read, statuses: read, and
actions: read for --binaries).
"""

import argparse
import os
import re
import sys

from ci_verified_tree import api, candidates, jobs_of, mac_verdict

VERSION = r"\d+\.\d+\.\d+(-(rc|beta)\d+)?"
RELEASE_WORKFLOW = ".github/workflows/release.yml"


def is_version_tag(ref, prefixes=("v",)):
    alternatives = "|".join(re.escape(p) for p in prefixes)
    return re.fullmatch(rf"refs/tags/({alternatives}){VERSION}", ref) is not None


def binaries_verdict(sha):
    why = f"no Release run on {sha[:9]}"
    for run in api(f"actions/runs?head_sha={sha}&per_page=100")["workflow_runs"]:
        if run["path"] != RELEASE_WORKFLOW:
            continue
        builds = {n: c for n, c in jobs_of(run["id"]).items() if n.startswith("Build ")}
        if builds and all(c == "success" for c in builds.values()):
            return True, f"Release run {run['id']} built {len(builds)} targets"
        why = f"Release run {run['id']} on {sha[:9]}: {builds or 'no build job'}"
    return False, why


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--tag")
    p.add_argument("--or-prefix", action="append", default=[])
    p.add_argument("--binaries", action="store_true")
    a = p.parse_args()

    ref = os.environ["GITHUB_REF"] if a.tag is None else f"refs/tags/{a.tag}"
    if not is_version_tag(ref, ["v", *a.or_prefix]):
        sys.exit(f"::error::publishing needs a version tag (vX.Y.Z), and this is {ref}. "
                 "Start the workflow on the tag; on a branch only a rehearsal runs.")
    shas = candidates(ref)
    ok, why = mac_verdict(shas)
    if not ok:
        sys.exit(f"::error::macOS is not verified for {ref}: {why}")
    print(f"{ref} is {shas[0]}; {why}")
    if a.binaries:
        ok, why = binaries_verdict(shas[0])
        if not ok:
            sys.exit(f"::error::the binaries of {ref} are not all built: {why}")
        print(why)


if __name__ == "__main__":
    main()
