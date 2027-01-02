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
    if ! since_ref="$(printf '%s\n' "$pull_requests" | python3 tools/ci/ci_push_base.py \
      --repository "$GITHUB_REPOSITORY" --git-ref "$GIT_REF" --head-sha "$HEAD_SHA")"; then
      echo "::warning::Cannot parse the topic PR metadata; using full CI"
      since_ref=""
    elif [ "$since_ref" = "no-open-pr" ]; then
      no_open_pr=true
    fi
  fi
  # A new topic must cover its entire branch, not just its last push.
  # Keep the bounded checkout: unavailable ancestry means full CI.
  # Stale or ambiguous PR metadata is not evidence of a default-branch
  # target. Only a confirmed empty query may use that fork point.
  target="$since_ref"
  if [ "$no_open_pr" = true ]; then
    target="${DEFAULT_BRANCH:-}"
  fi
  since_ref=""
  if [ -n "$target" ]; then
    # A PR target can advance independently of its topic. Send the actual
    # fork point so Jenkins can verify it as an ancestor of the pushed SHA.
    if [ "$no_open_pr" = false ] && candidate="$(git merge-base --all HEAD "$target" 2>/dev/null)"; then
      # Compare returns only one SHA. Never discard locally known ambiguity.
      if [[ "$candidate" =~ ^[0-9a-f]{40}$ ]]; then
        since_ref="$candidate"
      fi
    elif candidate="$(gh api --method GET \
      "repos/${GITHUB_REPOSITORY}/compare/${target}...${HEAD_SHA}" \
      --jq '.merge_base_commit.sha')" \
      && [[ "$candidate" =~ ^[0-9a-fA-F]{40}$ ]]; then
      if git merge-base --is-ancestor "$candidate" HEAD 2>/dev/null; then
        since_ref="${candidate,,}"
      fi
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
