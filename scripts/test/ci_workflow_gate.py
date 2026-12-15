#!/usr/bin/env python3
"""GitHub Actions workflow gate helpers for `.github/workflows/ci.yml`.

Centralizes duplicate PR routing, stale run cancellation, incremental base
resolution, and runner trust reporting in testable Python instead of large
inline bash/jq blocks in workflow YAML.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from ci_push_base import select_base  # noqa: E402

ZERO_SHA = "0" * 40
SHA40_RE = re.compile(r"^[0-9a-fA-F]{40}$")
ACTIVE_PUSH_STATUSES = frozenset(
    {"queued", "pending", "in_progress", "waiting", "requested"}
)
STALE_RUN_STATUSES = ("queued", "in_progress", "waiting", "requested")


def _retry_delay_seconds(default: float = 2.0) -> float:
    raw = os.environ.get("CI_GATE_SLEEP_SECONDS")
    if raw is None or raw == "":
        return default
    return float(raw)


def _run_cmd(cmd: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, text=True, capture_output=True, check=False)


def _gh_api_json(
    endpoint: str,
    *,
    method: str = "GET",
    fields: list[tuple[str, str]] | None = None,
    paginate: bool = False,
) -> tuple[Any | None, str | None]:
    cmd = ["gh", "api", "--method", method]
    if paginate:
        cmd.extend(["--paginate", "--slurp"])
    cmd.append(endpoint)
    for key, value in fields or []:
        cmd.extend(["-f", f"{key}={value}"])
    proc = _run_cmd(cmd)
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        return None, detail or f"gh api exited with {proc.returncode}"
    stdout = proc.stdout.strip()
    if not stdout:
        return None, None
    try:
        return json.loads(stdout), None
    except json.JSONDecodeError as exc:
        return None, f"invalid JSON from gh api {endpoint}: {exc}"


def _flatten_pages(payload: Any, list_key: str | None = None) -> list[Any]:
    if payload is None:
        return []
    pages = payload if isinstance(payload, list) else [payload]
    items: list[Any] = []
    for page in pages:
        if list_key is not None and isinstance(page, dict):
            page_items = page.get(list_key, [])
            if isinstance(page_items, list):
                items.extend(page_items)
        elif isinstance(page, list):
            items.extend(page)
        else:
            items.append(page)
    return items


def _write_output(name: str, value: str) -> None:
    output_path = os.environ.get("GITHUB_OUTPUT")
    line = f"{name}={value}\n"
    if output_path:
        with open(output_path, "a", encoding="utf-8") as handle:
            handle.write(line)
    else:
        sys.stdout.write(line)


def _append_summary(markdown: str) -> None:
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        with open(summary_path, "a", encoding="utf-8") as handle:
            handle.write(markdown)


def _warn(message: str) -> None:
    print(f"::warning::{message}", flush=True)


def route_duplicate_events() -> int:
    """Skip a same-repository pull_request CI run when a canonical push run owns it."""
    event_name = os.environ.get("EVENT_NAME", "")
    repository = os.environ.get("GITHUB_REPOSITORY", "")
    head_repository = os.environ.get("HEAD_REPOSITORY", "")
    head_sha = os.environ.get("HEAD_SHA", "")
    pr_head_ref = os.environ.get("PR_HEAD_REF", "")
    delay = _retry_delay_seconds()

    should_run = True
    if event_name == "pull_request" and head_repository == repository and repository:
        for attempt in range(1, 11):
            payload, err = _gh_api_json(
                f"repos/{repository}/actions/workflows/ci.yml/runs",
                fields=[
                    ("event", "push"),
                    ("branch", pr_head_ref),
                    ("head_sha", head_sha),
                    ("per_page", "100"),
                ],
                paginate=True,
            )
            if err is not None:
                _warn(f"Failed to query matching branch push runs: {err}")
                break

            matching_runs = [
                run
                for run in _flatten_pages(payload, "workflow_runs")
                if isinstance(run, dict)
                and run.get("event") == "push"
                and run.get("head_sha") == head_sha
                and run.get("head_branch") == pr_head_ref
                and run.get("conclusion") != "cancelled"
            ]

            if not matching_runs:
                # The pull_request record can become visible before its sibling push run.
                if attempt < 10:
                    time.sleep(delay)
                    continue
                break

            reusable_lines: list[str] = []
            route_query_failed = False

            for run in matching_runs:
                run_id = run.get("id")
                run_number = run.get("run_number")
                run_url = run.get("html_url", "")
                if not run_id:
                    continue

                state_payload, state_err = _gh_api_json(
                    f"repos/{repository}/actions/runs/{run_id}"
                )
                if state_err is not None or not isinstance(state_payload, dict):
                    _warn(
                        f"Failed to recheck branch push run #{run_number}: "
                        f"{state_err or 'invalid payload'}"
                    )
                    route_query_failed = True
                    continue

                if state_payload.get("conclusion") == "cancelled":
                    continue

                current_status = state_payload.get("status", "")
                if current_status in ACTIVE_PUSH_STATUSES:
                    # Push routing is canonical, so an unfinished matching run owns
                    # validation before GitHub materializes its matrix jobs.
                    pass
                elif current_status == "completed":
                    jobs_payload, jobs_err = _gh_api_json(
                        f"repos/{repository}/actions/runs/{run_id}/jobs",
                        fields=[("filter", "latest"), ("per_page", "100")],
                        paginate=True,
                    )
                    if jobs_err is not None:
                        _warn(
                            f"Failed to inspect branch push run #{run_number}: {jobs_err}"
                        )
                        route_query_failed = True
                        continue
                    active_matrix_jobs = [
                        job
                        for job in _flatten_pages(jobs_payload, "jobs")
                        if isinstance(job, dict)
                        and job.get("name") != "Plan CI"
                        and job.get("conclusion") not in {"skipped", "cancelled"}
                    ]
                    if not active_matrix_jobs:
                        continue
                else:
                    # Unknown push statuses must fail open.
                    continue

                reusable_lines.append(f"- #{run_number} ({current_status}): {run_url}")

            if route_query_failed:
                break
            if reusable_lines:
                should_run = False
                _append_summary(
                    "## Duplicate pull request CI skipped\n\n"
                    "A branch push run already owns validation for this pull request head commit.\n\n"
                    + "\n".join(reusable_lines)
                    + "\n"
                )
            break

    _write_output("should_run", "true" if should_run else "false")
    return 0


def _is_stale_run(
    run: dict[str, Any],
    *,
    event_name: str,
    current_run_number: int,
    ref_name: str,
    pr_number: int | None,
    pr_head_ref: str,
    pr_head_repo_id: int | None,
) -> bool:
    run_number = run.get("run_number")
    if not isinstance(run_number, int) or run_number >= current_run_number:
        return False

    if event_name == "pull_request":
        if run.get("event") != "pull_request":
            return False
        pull_requests = run.get("pull_requests") or []
        if isinstance(pull_requests, list) and pull_requests:
            return pr_number is not None and any(
                isinstance(pr, dict) and pr.get("number") == pr_number
                for pr in pull_requests
            )
        head_repo = run.get("head_repository")
        return (
            bool(pr_head_ref)
            and pr_head_repo_id is not None
            and run.get("head_branch") == pr_head_ref
            and isinstance(head_repo, dict)
            and head_repo.get("id") == pr_head_repo_id
        )

    return run.get("head_branch") == ref_name and run.get("event") == event_name


def cancel_stale_runs() -> int:
    """Cancel older queued or in-progress CI runs for the same PR or branch."""
    repository = os.environ.get("GITHUB_REPOSITORY", "")
    event_name = os.environ.get("EVENT_NAME", "")
    current_run_number = int(os.environ.get("CURRENT_RUN_NUMBER", "0"))
    ref_name = os.environ.get("REF_NAME", "")
    pr_head_ref = os.environ.get("PR_HEAD_REF", "")
    pr_number_raw = os.environ.get("PR_NUMBER", "")
    pr_number = int(pr_number_raw) if pr_number_raw.isdigit() else None
    pr_head_repo_id_raw = os.environ.get("PR_HEAD_REPOSITORY_ID", "")
    pr_head_repo_id = (
        int(pr_head_repo_id_raw) if pr_head_repo_id_raw.isdigit() else None
    )
    delay = _retry_delay_seconds()

    for status in STALE_RUN_STATUSES:
        payload, err = _gh_api_json(
            f"repos/{repository}/actions/workflows/ci.yml/runs?status={status}&per_page=100",
            paginate=True,
        )
        if err is not None:
            _warn(f"Failed to query stale CI runs with status '{status}': {err}")
            continue

        for run in _flatten_pages(payload, "workflow_runs"):
            if not isinstance(run, dict):
                continue
            if not _is_stale_run(
                run,
                event_name=event_name,
                current_run_number=current_run_number,
                ref_name=ref_name,
                pr_number=pr_number,
                pr_head_ref=pr_head_ref,
                pr_head_repo_id=pr_head_repo_id,
            ):
                continue
            run_id = run.get("id")
            run_number = run.get("run_number")
            run_url = run.get("html_url", "")
            if not run_id:
                continue

            _, cancel_err = _gh_api_json(
                f"repos/{repository}/actions/runs/{run_id}/cancel",
                method="POST",
            )
            if cancel_err is not None:
                _warn(f"Failed to cancel stale CI run #{run_number}: {run_url}")

            time.sleep(delay)

            state_payload, state_err = _gh_api_json(
                f"repos/{repository}/actions/runs/{run_id}"
            )
            if state_err is not None or not isinstance(state_payload, dict):
                _warn(
                    f"Failed to recheck stale CI run #{run_number}: "
                    f"{state_err or 'invalid payload'}"
                )
                continue

            if state_payload.get("status") != "completed":
                _, force_err = _gh_api_json(
                    f"repos/{repository}/actions/runs/{run_id}/force-cancel",
                    method="POST",
                )
                if force_err is not None:
                    _warn(
                        f"Failed to force-cancel stale CI run #{run_number}: {run_url}"
                    )

    return 0


def _is_empty_or_zero_sha(value: str) -> bool:
    return not value or value == ZERO_SHA


def resolve_since_ref() -> int:
    """Resolve the incremental base commit SHA for `ci_plan.py`."""
    repository = os.environ.get("GITHUB_REPOSITORY", "")
    repository_owner = os.environ.get("GITHUB_REPOSITORY_OWNER", "")
    event_name = os.environ.get("EVENT_NAME", "")
    git_ref = os.environ.get("GIT_REF", "")
    head_sha = os.environ.get("HEAD_SHA", "")
    default_branch = os.environ.get("DEFAULT_BRANCH", "")
    since_sha = os.environ.get("SINCE_SHA", "")
    push_before_sha = os.environ.get("PUSH_BEFORE_SHA", "")
    pr_base_sha = os.environ.get("PR_BASE_SHA", "")

    since_ref = ""
    if (
        event_name == "push"
        and git_ref.startswith("refs/heads/")
        and git_ref not in {"refs/heads/dev", "refs/heads/main"}
    ):
        no_open_pr = False
        branch = git_ref.removeprefix("refs/heads/")
        payload, err = _gh_api_json(
            f"repos/{repository}/pulls",
            fields=[
                ("state", "open"),
                ("head", f"{repository_owner}:{branch}"),
                ("per_page", "100"),
            ],
            paginate=True,
        )
        if err is None and payload is not None:
            try:
                selected = select_base(payload, repository, git_ref, head_sha)
                since_ref = selected or ""
                if (
                    isinstance(payload, list)
                    and all(isinstance(page, list) and len(page) == 0 for page in payload)
                ):
                    no_open_pr = True
            except ValueError:
                _warn("Cannot parse the topic PR metadata; using full CI")
                since_ref = ""

        # A new topic must cover its entire branch, not just its last push.
        # Keep the bounded checkout: unavailable ancestry means full CI.
        # Only a confirmed empty open-PR query may use the default-branch fork point.
        if no_open_pr and default_branch:
            compare_payload, compare_err = _gh_api_json(
                f"repos/{repository}/compare/{default_branch}...{head_sha}"
            )
            if compare_err is None and isinstance(compare_payload, dict):
                candidate = (compare_payload.get("merge_base_commit") or {}).get(
                    "sha", ""
                )
                if isinstance(candidate, str) and SHA40_RE.fullmatch(candidate):
                    verified = _run_cmd(["git", "merge-base", "HEAD", candidate])
                    if verified.returncode == 0 and verified.stdout.strip() == candidate:
                        since_ref = candidate

        if not since_ref:
            _warn("Cannot verify the complete topic range; using full CI")
    elif event_name == "pull_request":
        since_ref = pr_base_sha
    elif event_name == "push" and not _is_empty_or_zero_sha(push_before_sha):
        since_ref = push_before_sha
    elif event_name == "workflow_dispatch" and not _is_empty_or_zero_sha(since_sha):
        since_ref = since_sha
    else:
        proc = _run_cmd(["git", "rev-parse", "--verify", "HEAD^"])
        since_ref = proc.stdout.strip() if proc.returncode == 0 else ""

    _write_output("since_ref", since_ref)
    return 0


def record_runner_trust() -> int:
    """Append runner trust metadata to the GitHub step summary."""
    proc = _run_cmd(["git", "rev-parse", "HEAD"])
    if proc.returncode != 0:
        print(proc.stderr, file=sys.stderr)
        return proc.returncode
    checkout_sha = proc.stdout.strip()
    repository = os.environ.get("GITHUB_REPOSITORY", "")
    head_repository = os.environ.get("HEAD_REPOSITORY", "") or repository
    _append_summary(
        "\n".join(
            [
                "## Runner trust",
                "",
                f"- Event: `{os.environ.get('EVENT_NAME', '')}`",
                f"- Actor: `{os.environ.get('ACTOR', '')}`",
                f"- Workflow repository: `{repository}`",
                f"- Workflow repository owner: `{os.environ.get('REPOSITORY_OWNER', '')}`",
                f"- Base reference: `{os.environ.get('BASE_REF', '')}`",
                f"- Head repository: `{head_repository}`",
                f"- Head revision: `{os.environ.get('HEAD_SHA', '')}`",
                f"- Checkout revision: `{checkout_sha}`",
                "- Runner allocation and exclusions are recorded by the CI planner below.",
                "",
            ]
        )
        + "\n"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    subparsers.add_parser("route", help="Route duplicate pull_request vs push events")
    subparsers.add_parser("cancel-stale", help="Cancel older queued or running CI runs")
    subparsers.add_parser(
        "resolve-since", help="Resolve incremental base commit SHA"
    )
    subparsers.add_parser("record-trust", help="Record runner trust step summary")
    args = parser.parse_args(argv)

    dispatch = {
        "route": route_duplicate_events,
        "cancel-stale": cancel_stale_runs,
        "resolve-since": resolve_since_ref,
        "record-trust": record_runner_trust,
    }
    return dispatch[args.command]()


if __name__ == "__main__":
    sys.exit(main())
