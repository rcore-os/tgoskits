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
  no_open_pr=false
  if pull_requests="$(gh api --method GET --paginate --slurp \
    "repos/${GITHUB_REPOSITORY}/pulls" \
    -f state=open \
    -f head="${GITHUB_REPOSITORY_OWNER}:${GIT_REF#refs/heads/}" \
    -f per_page=100)"; then
    if ! since_ref="$(printf '%s\n' "$pull_requests" | python3 scripts/test/ci_push_base.py \
      --repository "$GITHUB_REPOSITORY" --git-ref "$GIT_REF" --head-sha "$HEAD_SHA")"; then
      echo "::warning::Cannot parse the topic PR metadata; using full CI"
      since_ref=""
    elif printf '%s\n' "$pull_requests" | jq -e 'all(.[]; type == "array" and length == 0)' >/dev/null; then
      no_open_pr=true
    fi
  fi
  # A new topic must cover its entire branch, not just its last push.
  # Keep the bounded checkout: unavailable ancestry means full CI.
  # Stale or ambiguous PR metadata is not evidence of a default-branch
  # target. Only a confirmed empty query may use that fork point.
  if [ "$no_open_pr" = true ] && [ -n "${DEFAULT_BRANCH:-}" ]; then
    if candidate="$(gh api --method GET \
      "repos/${GITHUB_REPOSITORY}/compare/${DEFAULT_BRANCH}...${HEAD_SHA}" \
      --jq '.merge_base_commit.sha')" \
      && [[ "$candidate" =~ ^[0-9a-fA-F]{40}$ ]] \
      && verified="$(git merge-base HEAD "$candidate" 2>/dev/null)" \
      && [ "$verified" = "$candidate" ]; then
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
  since_ref="$SINCE_SHA"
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
