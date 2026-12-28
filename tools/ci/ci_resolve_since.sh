#!/usr/bin/env bash
# Resolve the incremental base commit for CI impact analysis and export
# `since_ref` and `save_cache` to $GITHUB_OUTPUT.
set -euo pipefail

is_empty_or_zero_sha() {
  local value="$1"
  [ -z "$value" ] || [ "$value" = "0000000000000000000000000000000000000000" ]
}

if [ "${EVENT_NAME:-}" = "push" ] \
  && [[ "${GIT_REF:-}" == refs/heads/* ]] \
  && [ "$GIT_REF" != "refs/heads/dev" ] \
  && [ "$GIT_REF" != "refs/heads/main" ]; then
  since_ref=""
  compare_target=""
  if pull_requests="$(gh api --method GET --paginate --slurp \
    "repos/${GITHUB_REPOSITORY}/pulls" \
    -f state=open \
    -f head="${GITHUB_REPOSITORY_OWNER}:${GIT_REF#refs/heads/}" \
    -f per_page=100)"; then
    if ! pr_base="$(printf '%s\n' "$pull_requests" | python3 tools/ci/ci_push_base.py \
      --repository "$GITHUB_REPOSITORY" --git-ref "$GIT_REF" --head-sha "$HEAD_SHA")"; then
      echo "::warning::Cannot parse the topic PR metadata; using full CI"
    elif [ "$pr_base" = "no-open-pr" ]; then
      compare_target="${DEFAULT_BRANCH:-}"
    elif [ -n "$pr_base" ]; then
      # Compare reports only one SHA, so preserve any locally visible ambiguity.
      if candidate="$(git merge-base --all HEAD "$pr_base" 2>/dev/null)"; then
        if [[ "$candidate" =~ ^[0-9a-f]{40}$ ]]; then
          since_ref="$candidate"
        fi
      else
        compare_target="$pr_base"
      fi
    fi
  fi
  # Every downstream checkout must be able to use the same fork point.
  if [ -n "$compare_target" ]; then
    if candidate="$(gh api --method GET \
      "repos/${GITHUB_REPOSITORY}/compare/${compare_target}...${HEAD_SHA}" \
      --jq '.merge_base_commit.sha')" \
      && [[ "$candidate" =~ ^[0-9a-fA-F]{40}$ ]] \
      && git merge-base --is-ancestor "$candidate" HEAD 2>/dev/null; then
      since_ref="$candidate"
    fi
  fi
  if [ -z "$since_ref" ]; then
    echo "::warning::Cannot verify the complete topic range; using full CI"
  fi
elif [ "${EVENT_NAME:-}" = "pull_request" ]; then
  since_ref="${PR_BASE_SHA:-}"
elif [ "${EVENT_NAME:-}" = "push" ] && ! is_empty_or_zero_sha "${PUSH_BEFORE_SHA:-}"; then
  since_ref="$PUSH_BEFORE_SHA"
elif [ "${EVENT_NAME:-}" = "workflow_dispatch" ] && ! is_empty_or_zero_sha "${SINCE_SHA:-}"; then
  if ! [[ "$SINCE_SHA" =~ ^[0-9a-fA-F]{40}$ ]]; then
    echo "::error::since_sha must be a full 40-character commit SHA" >&2
    exit 1
  fi
  since_ref="${SINCE_SHA,,}"
else
  since_ref="$(git rev-parse --verify HEAD^ 2>/dev/null)" || since_ref=""
fi

save_cache=false
if [ "${EVENT_NAME:-}" = "push" ] \
  && { [ "${GIT_REF:-}" = "refs/heads/main" ] || [ "${GIT_REF:-}" = "refs/heads/dev" ]; }; then
  save_cache=true
fi

{
  echo "since_ref=${since_ref}"
  echo "save_cache=${save_cache}"
} >> "$GITHUB_OUTPUT"
