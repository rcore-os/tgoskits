#!/usr/bin/env python3
"""Find an unambiguous open-PR base for a same-repository topic push."""

import argparse
import json
import re
import sys


def select_base(payload, repository: str, git_ref: str, head_sha: str) -> str | None:
    if not git_ref.startswith("refs/heads/") or git_ref in {
        "refs/heads/dev", "refs/heads/main"
    }:
        return None
    if not isinstance(payload, list):
        raise ValueError("pull request metadata must be a JSON array")
    # gh api --paginate --slurp returns one array per API page.
    records = [record for page in payload for record in (page if isinstance(page, list) else [page])]
    bases = set()
    for record in records:
        if not isinstance(record, dict) or record.get("state") != "open":
            continue
        head, base = record.get("head"), record.get("base")
        if not isinstance(head, dict) or not isinstance(base, dict):
            continue
        head_repository, base_repository = head.get("repo"), base.get("repo")
        if not isinstance(head_repository, dict) or not isinstance(base_repository, dict):
            continue
        if head_repository.get("full_name") != repository:
            continue
        if base_repository.get("full_name") != repository:
            continue
        if head.get("ref") != git_ref.removeprefix("refs/heads/") or head.get("sha") != head_sha:
            continue
        sha = base.get("sha", "")
        if isinstance(sha, str) and re.fullmatch(r"[0-9a-fA-F]{40}", sha):
            bases.add(sha.lower())
    return next(iter(bases)) if len(bases) == 1 else None


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--git-ref", required=True)
    parser.add_argument("--head-sha", required=True)
    args = parser.parse_args()
    pages = json.load(sys.stdin)
    base = select_base(pages, args.repository, args.git_ref, args.head_sha)
    if base:
        print(base)
    elif isinstance(pages, list) and all(page == [] for page in pages):
        # Only a confirmed empty query lets the caller compare with the default branch.
        print("no-open-pr")


if __name__ == "__main__":
    main()
