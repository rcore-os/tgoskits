"""GitHub HTTP operations, validated pagination and manual workflow identity."""

import http.client
import json
import os
import re
import time
from urllib.parse import urlencode, urlsplit

RETRY_INTERVAL = 5


class GitHubNotFound(ValueError):
    """A workflow job may not yet be visible after a delivery."""


class ChecksPending(ValueError):
    """A partial Checks snapshot must be read again before selecting work."""


def github_get(path, *, first_page=False):
    """Retry transient reads only. Never repeat a build submission."""
    for delay in (1, 2, 0):
        try:
            return github_request(path, first_page=first_page)
        except (OSError, http.client.HTTPException):
            if not delay:
                raise
            time.sleep(delay)


def github_request(path, *, first_page=False, payload=None, patch=False):
    """Require complete results unless searching for a positive match."""
    repo = os.environ["GITHUB_REPOSITORY"]
    url = urlsplit(os.environ["GITHUB_API_URL"])
    if url.scheme == "https":
        connection = http.client.HTTPSConnection
    elif url.scheme == "http" and url.hostname in ("127.0.0.1", "::1"):
        connection = http.client.HTTPConnection
    else:
        raise ValueError("Expected an HTTPS GitHub API endpoint")
    client = connection(url.hostname, url.port, timeout=5)
    try:
        body = json.dumps(payload).encode() if payload is not None else None
        client.request("PATCH" if patch else "POST" if body else "GET", f"{url.path.rstrip('/')}/repos/{repo}/{path}", body=body, headers={
            "Content-Type": "application/json",
            "Authorization": "Bearer " + os.environ["GITHUB_TOKEN"],
            "User-Agent": "tgoskits-jenkins",
            "Accept": "application/vnd.github+json",
        })
        response = client.getresponse()
        if response.status == 404:
            raise GitHubNotFound("GitHub resource not found")
        if response.status in (408, 429, 500, 502, 503, 504):
            raise OSError(f"Temporary GitHub HTTP {response.status}")
        if response.status != (201 if body and not patch else 200) or (not first_page and 'rel="next"' in response.getheader("Link", "")):
            raise ValueError("Incomplete GitHub API response")
        return json.load(response)
    finally:
        client.close()


def branch_pulls(branch):
    """Look up open PRs for this same-repository branch."""
    repo = os.environ["GITHUB_REPOSITORY"]
    query = urlencode(dict(state="open", head=f"{repo.split('/')[0]}:{branch}", per_page=100))
    pulls = github_get(f"pulls?{query}")
    if not isinstance(pulls, list):
        raise ValueError("Invalid GitHub PR listing")
    return [pr for pr in pulls if pr["state"] == "open"
            and pr["head"]["ref"] == branch
            and pr["head"]["repo"]["full_name"] == repo and pr["base"]["repo"]["full_name"] == repo]


def workflow_request(run_id, attempt):
    key = f"{run_id}-{attempt}"
    if not re.fullmatch("[1-9][0-9]*-[1-9][0-9]*", key):
        raise ValueError("Invalid workflow identity")
    return key


def page_items(read, path, key, *, deadline=None, max_pages=None):
    """Reject truncated or changing pages before the caller acts on their contents."""
    separator = "&" if "?" in path else "?"
    seen = set()
    total = None
    offset = 0
    while total is None or offset < total:
        if deadline is not None and time.monotonic() >= deadline:
            raise TimeoutError("Workflow selection timed out")
        page = offset // 100 + 1
        if max_pages and page > max_pages:
            raise ValueError("Incomplete job history")
        data = read(f"{path}{separator}per_page=100&page={page}", first_page=True)
        rows = data[key]
        count = data.get("total_count")
        if (type(count) is not int or count < 0 or (total is not None and count != total)
                or not isinstance(rows, list) or len(rows) != min(100, count - offset)):
            raise ChecksPending("Incomplete or changing GitHub page")
        total = count
        # A stable count alone cannot detect overlap between adjacent pages.
        if total > 100:
            for row in rows:
                if type(row.get("id")) is not int or row["id"] in seen:
                    raise ChecksPending("Missing or repeated GitHub record across pages")
                seen.add(row["id"])
        yield from rows
        offset += len(rows)


def check_runs(sha, *, name=None):
    query = urlencode({"check_name": name}) + "&" if name else ""
    return page_items(github_get, f"commits/{sha}/check-runs?{query}filter=all", "check_runs")


def job_history(run, read):
    jobs = {}
    path = f"actions/runs/{run['id']}/jobs?filter=all"
    for item in page_items(read, path, "jobs", max_pages=100):
        if item["id"] in jobs:
            raise ChecksPending("Duplicate workflow job")
        jobs[item["id"]] = item
    return [item for item in jobs.values() if item["head_sha"] == run["head_sha"]]


TRIGGER = "Jenkins / On demand"


def dispatch_step(job, conclusion):
    return any(step["name"] == "Webhook dispatch" and step.get("conclusion") == conclusion
               for step in job.get("steps", []))


def trigger_origin(run, job_name, read):
    """A new selection starts a new chain. Partial retries keep its first accepted plan."""
    attempt = run["run_attempt"]
    if attempt == 1:
        return None
    for index in range(3):
        try:
            history = job_history(run, read)
            current = {item["name"] for item in history if item["run_attempt"] == attempt}
            plans = [item["run_attempt"] for item in history if item["name"] in ("Plan CI", "Select CI")
                     and item.get("conclusion") == "success" and item["run_attempt"] <= attempt]
            if job_name not in current or not plans:
                raise ChecksPending("Workflow jobs not indexed")
            if job_name == "Verify Preflight" and TRIGGER in current:
                return None
            first = max(plans)
            return min((item["run_attempt"] for item in history if item["name"] == TRIGGER
                        and first <= item["run_attempt"] < attempt and item.get("conclusion") == "success"),
                       default=None)
        except ChecksPending:
            if index == 2:
                raise
            time.sleep(RETRY_INTERVAL)
