#!/usr/bin/env bash
# Re-request hosted runners for a finished CI run whose only failures are jobs
# that never got a runner. Rendered into .github/workflows/ci-retry.yml.
#
# A job counts only when it ran no step, was assigned no runner and carries
# GitHub's own "was not acquired by Runner" annotation. Any other failed job is
# a real failure and nothing is re-run. `gate` is not judged: it fails closed
# on the missing evidence of the jobs above. At most MAX_REQUESTS re-requests
# follow the first attempt. DRY_RUN=1 prints the decision and changes nothing.
set -euo pipefail

: "${GITHUB_REPOSITORY:?}" "${RUN_ID:?}" "${RUN_ATTEMPT:?}"
MAX_REQUESTS=3
api="repos/$GITHUB_REPOSITORY"

jobs='[]'
page=1
while :; do
  batch="$(gh api "$api/actions/runs/$RUN_ID/attempts/$RUN_ATTEMPT/jobs?per_page=100&page=$page" --jq '.jobs')"
  jobs="$(jq -n --argjson a "$jobs" --argjson b "$batch" '$a + $b')"
  [ "$(jq 'length' <<<"$batch")" -eq 100 ] || break
  page=$((page + 1))
done

failed="$(jq -c '[.[] | select(.name != "gate" and (.conclusion == "failure" or .conclusion == "cancelled" or .conclusion == "timed_out"))]' <<<"$jobs")"
if [ "$(jq 'length' <<<"$failed")" -eq 0 ]; then
  echo "run $RUN_ID attempt $RUN_ATTEMPT: no failed job besides gate; nothing to re-request"
  exit 0
fi

unacquired=()
while IFS=$'\t' read -r id started name; do
  if [ "$started" = true ]; then
    echo "run $RUN_ID attempt $RUN_ATTEMPT: '$name' ran on a runner and failed; not re-running"
    exit 0
  fi
  if ! gh api "$api/check-runs/$id/annotations" --jq '.[].message' | grep -q 'was not acquired by Runner'; then
    echo "run $RUN_ID attempt $RUN_ATTEMPT: '$name' did not start, but not for a missing runner; not re-running"
    exit 0
  fi
  unacquired+=("$name")
done < <(jq -r '.[] | [.id, ((.runner_id // 0) != 0 or (.steps | length) > 0), .name] | @tsv' <<<"$failed")

printf 'runner never acquired: %s\n' "${unacquired[@]}"
if [ "$RUN_ATTEMPT" -gt "$MAX_REQUESTS" ]; then
  echo "run $RUN_ID: $MAX_REQUESTS re-requests already made; leaving attempt $RUN_ATTEMPT failed"
  exit 0
fi
if [ "${DRY_RUN:-0}" = 1 ]; then
  echo "run $RUN_ID attempt $RUN_ATTEMPT: would re-run failed jobs (dry run)"
  exit 0
fi
gh api -X POST "$api/actions/runs/$RUN_ID/rerun-failed-jobs" >/dev/null
echo "run $RUN_ID: re-requested runners after attempt $RUN_ATTEMPT"
