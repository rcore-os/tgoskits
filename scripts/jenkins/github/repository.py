"""Resolve a signed repository delivery without consulting GitHub Actions."""

import base64
import http.client
import os
import re
import tomllib
import uuid
from urllib.parse import quote

import github_api as gh

REPO = "rcore-os/tgoskits"
MAINLINE = ("main", "dev")
BRANCHES = (*MAINLINE, "jenkins-test", "feat/ci-jenkins-qemu")
EMPTY = "0" * 40
LOOKUP_ERRORS = (OSError, http.client.HTTPException, ValueError, KeyError, TypeError)


def revision(value):
    return isinstance(value, str) and re.fullmatch("[0-9a-f]{40}", value) and value != EMPTY


def request_id(sha, ref, target="", base=""):
    """A push attached to a PR and its synchronize delivery share this key."""
    identity = f"https://github.com/{REPO}/jenkins/{sha}/{ref}:{target}:{base}"
    return f"gh-{uuid.uuid5(uuid.NAMESPACE_URL, identity).int}-1"


def shareable_topic(branch, action):
    return branch in BRANCHES and branch not in MAINLINE and action in ("opened", "synchronize", "reopened")


def push_request(sha, branch, fork):
    """A topic run covers one cumulative range. Mainline always runs the full plan."""
    key = "" if branch in MAINLINE else fork or "full"
    return request_id(sha, "refs/heads/" + branch, base=key)


def verifier_requests(sha, *, registered=()):
    """Use immutable event inputs, never the current list of open PRs."""
    requests = []
    if os.environ["GITHUB_EVENT_NAME"] == "pull_request":
        number, target, base = (os.environ[k] for k in ("PR_NUMBER", "GITHUB_BASE_REF", "PR_BASE_SHA"))
        if not re.fullmatch("[1-9][0-9]*", number) or target not in BRANCHES or not revision(base):
            raise ValueError("Missing PR identity")
        requests.append(request_id(sha, f"refs/pull/{number}/head", target, base))
        branch = os.getenv("GITHUB_HEAD_REF")
        if not shareable_topic(branch, os.getenv("PR_ACTION")):
            return requests
        try:
            if (policy(sha) or {}).get("mode") != "hybrid":
                return requests
            requests.append(push_request(sha, branch, ""))
            fork = merge_base(base, sha, verifying=True)
        except LOOKUP_ERRORS:
            # Only use identities already established before the failed lookup.
            if any(key in registered for key in requests):
                return requests
            raise
    else:
        ref = os.environ["GITHUB_REF"]
        branch = ref.removeprefix("refs/heads/")
        if os.environ["GITHUB_EVENT_NAME"] != "push" or not ref.startswith("refs/heads/") or branch not in BRANCHES:
            raise ValueError("Missing repository identity")
        fork = os.getenv("PUSH_FORK_POINT", "")
        if fork and not revision(fork):
            raise ValueError("Invalid push fork point")
        requests.append(push_request(sha, branch, ""))
    if fork and branch not in MAINLINE:
        requests.insert(0, push_request(sha, branch, fork))
    return requests


def policy(control):
    # Opt in on the trusted revision. In particular a PR cannot enable its own base.
    path = "scripts/jenkins/github/events.toml"
    try:
        obj = gh.github_get(f"contents/{path}?ref={control}")
    except gh.GitHubNotFound:
        return None
    if obj["type"] != "file" or obj["encoding"] != "base64":
        raise ValueError("Expected a repository dispatch policy")
    config = tomllib.loads(base64.b64decode(obj["content"]).decode())
    if config["mode"] == "disabled":
        return None
    if config["mode"] not in ("system", "hybrid"):
        raise ValueError("Unsupported repository dispatch mode")
    return config


def current_head(branch):
    ref = gh.github_get("git/ref/heads/" + quote(branch, safe="/"))
    if (ref["ref"] != "refs/heads/" + branch or ref["object"]["type"] != "commit"
            or not revision(ref["object"]["sha"])):
        raise ValueError("Invalid GitHub branch tip")
    return ref["object"]["sha"]


def active_pr(pr, sha, target):
    return (pr["state"] == "open" and target in BRANCHES and pr["base"]["ref"] == target
            and pr["head"]["sha"] == sha and (pr["head"].get("repo") or {}).get("full_name") == REPO
            and pr["base"]["repo"]["full_name"] == REPO and type(pr["number"]) is int and pr["number"] > 0
            and (pr.get("user") or {}).get("login") != "dependabot[bot]")


def topic_base(pulls, sha, default):
    """An uncertain fork point requests all checks. Jenkins verifies ancestry locally."""
    if pulls:
        if len(pulls) != 1 or pulls[0]["head"]["sha"] != sha:
            return ""
        target = pulls[0]["base"]["sha"]
        if not revision(target):
            return ""
    elif default in MAINLINE:
        target = default
    else:
        return ""
    return merge_base(target, sha)


def merge_base(target, sha, *, verifying=False):
    try:
        data = gh.github_get(f"compare/{target}...{sha}?per_page=1", first_page=True)
        base = data["merge_base_commit"]["sha"]
        if not revision(base):
            raise ValueError("Invalid merge base")
        return base
    except LOOKUP_ERRORS as error:
        # A verifier must not permanently discard an incremental request
        # because GitHub returned an incomplete comparison on the first read.
        if verifying:
            raise OSError("Cannot confirm the GitHub comparison base") from error
        return ""


def relevant(config, *, pr=None, before="", sha=""):
    """Mirror native path filters only for a provably complete change list."""
    if config["mode"] != "hybrid":
        return True
    try:
        if pr:
            count = pr.get("changed_files")
            if type(count) is not int or not 0 < count <= 100:
                return True
            files = gh.github_get(f"pulls/{pr['number']}/files?per_page=100")
            if len(files) != count:
                return True
        elif before:
            diff = gh.github_get(f"compare/{before}...{sha}?per_page=1", first_page=True)
            files = diff["files"]
            if diff["status"] != "ahead" or len(files) >= 300:
                return True
        else:
            return True
        paths = {row["filename"] for row in files} | {row["previous_filename"] for row in files if row.get("previous_filename")}
        if not paths:
            return True
        if pr:
            return any(not path.endswith(".md") and (path in config["files"] or path.startswith(tuple(config["directories"])))
                       for path in paths)
        return any(not path.endswith((".md", ".rst", ".adoc")) and not {"docs", "doc"}.intersection(path.split("/")[:-1])
                   for path in paths)
    except LOOKUP_ERRORS:
        return True


def pull_request(pr, sha, base, config, action):
    if not config or (base == pr["base"]["sha"] and not relevant(config, pr=pr)):
        return None
    ref, target = f"refs/pull/{pr['number']}/head", pr["base"]["ref"]
    branch = pr["head"]["ref"]
    if shareable_topic(branch, action) and pr["base"]["sha"] == base:
        # Only coalescing is optional. The PR and its base policy are already verified.
        try:
            pulls = gh.branch_pulls(branch)
            if (len(pulls) == 1 and pulls[0]["number"] == pr["number"]
                    and active_pr(pulls[0], sha, target) and pulls[0]["base"]["sha"] == base
                    and current_head(branch) == sha and (policy(sha) or {}).get("mode") == config["mode"]):
                return push_params(branch, sha, config, merge_base(base, sha))
        except LOOKUP_ERRORS:
            print("Cannot confirm a matching push. Keeping the independent PR request.")
    params = dict(EXPECTED_SHA=sha, REQUEST_ID=request_id(sha, ref, target, base), CI_EVENT="pull_request",
                  SINCE_REF=base, CI_REF=ref, PR_TARGET=target)
    if config["mode"] == "hybrid":
        params.update(CI_EVENT="incremental", PR_BASE_SHA=base)
    return params


def resolve():
    env = os.environ
    if (env.get("HOOK_REPO") != REPO or env["GITHUB_REPOSITORY"] != REPO
            or env.get("HOOK_SENDER") == "dependabot[bot]"):
        return None
    action = env.get("HOOK_ACTION")
    if action:
        number, target = env.get("HOOK_PR", ""), env.get("HOOK_TARGET")
        sha, base = env.get("HOOK_HEAD"), env.get("HOOK_BASE")
        if (action not in ("opened", "synchronize", "reopened", "edited") or target not in BRANCHES
                or action == "edited" and env.get("HOOK_PREVIOUS", "") in ("", target)
                or env.get("HOOK_FORK") != REPO or not re.fullmatch("[1-9][0-9]*", number)
                or not revision(sha) or not revision(base)):
            return None
        pr = gh.github_get("pulls/" + number)
        if str(pr["number"]) != number or not active_pr(pr, sha, target):
            return None
        # A moving target must never silently change the trusted control revision.
        return pull_request(pr, sha, base, policy(base), action)

    ref, sha = env.get("HOOK_REF", ""), env.get("HOOK_AFTER")
    branch = ref.removeprefix("refs/heads/")
    if not ref.startswith("refs/heads/") or branch not in BRANCHES or not revision(sha):
        return None
    if branch not in MAINLINE and current_head(branch) != sha:
        return None
    config = policy(sha)
    if not config:
        return None
    before = env.get("HOOK_BEFORE", "")
    before = before if revision(before) else ""
    if not relevant(config, before=before, sha=sha):
        return None
    since = before
    if branch not in MAINLINE:
        try:
            since = topic_base(gh.branch_pulls(branch), sha, env.get("HOOK_DEFAULT"))
        except LOOKUP_ERRORS:
            # An unavailable listing cannot prove that there is no open PR.
            print("Cannot confirm the branch comparison range. Requesting full CI.")
            since = ""
    return push_params(branch, sha, config, since)


def push_params(branch, sha, config, since):
    ref = "refs/heads/" + branch
    event = "push"
    if config["mode"] == "hybrid":
        event = "incremental" if since and branch not in MAINLINE else "full"
    return dict(EXPECTED_SHA=sha, REQUEST_ID=push_request(sha, branch, since), CI_EVENT=event, SINCE_REF=since, CI_REF=ref)
