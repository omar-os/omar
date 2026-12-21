#!/usr/bin/env bash
# Report a scheduled nightly run, from a final job that runs `if: always()`.
#   report-nightly.sh "tracking issue title"
# Passed: nothing to report. Anything else: each job that did not pass,
# classified (failed / timed out / never started / cancelled), as a comment on
# the tracking issue (reopened if closed, assignees mentioned; never opened).
# Needs GH_TOKEN, GH_REPO and the GITHUB_* run variables.
set -euo pipefail

title=$1
run="$GITHUB_SERVER_URL/$GH_REPO/actions/runs/$GITHUB_RUN_ID"
# The day the run started: a run queued until cancelled ends a day later.
day=$(gh api "repos/$GH_REPO/actions/runs/$GITHUB_RUN_ID" --jq '.run_started_at[:10]')

# Completed jobs only: this report job is still running.
jobs=$(gh api --paginate "repos/$GH_REPO/actions/runs/$GITHUB_RUN_ID/attempts/$GITHUB_RUN_ATTEMPT/jobs" \
  --jq '.jobs[] | select(.status == "completed")
        | [.id, .conclusion, (if (.runner_name // "") == "" or (.steps | length) == 0 then "idle" else "ran" end), .name]
        | @tsv')

problems=()
while IFS=$'\t' read -r id conclusion ran name; do
  [[ -n $id ]] || continue
  case $conclusion in
    success | skipped | neutral) continue ;;
    failure) why="failed" ;;
    timed_out) why="timed out" ;;
    *)
      if [[ $ran == idle ]]; then
        why="never started (no runner picked it up)"
      elif [[ $(gh api "repos/$GH_REPO/check-runs/$id/annotations" --jq '.[].message') == \
        *"exceeded the maximum execution time"* ]]; then
        why="timed out"
      else
        why="cancelled"
      fi ;;
  esac
  problems+=("- $name: $why")
done <<<"$jobs"

if [[ ${#problems[@]} -eq 0 ]]; then
  echo "Nightly $day passed: $run"
  exit 0
fi

issue=$(gh issue list --state all --search "in:title \"$title\"" --json number,title \
  --jq "[.[] | select(.title == \"$title\")] | sort_by(.number) | first | .number // empty")
if [[ -z $issue ]]; then
  echo "::error::no issue titled '$title'; open it once and assign whoever should hear" >&2
  exit 1
fi
read -r state who < <(gh issue view "$issue" --json state,assignees \
  --jq '[.state] + [.assignees[].login | "@" + .] | join(" ")')
if [[ -z ${who:-} ]]; then
  echo "::warning::nobody is assigned to issue #$issue ('$title'); assign whoever should hear about nightly failures"
fi
if [[ $state == CLOSED ]]; then
  gh issue reopen "$issue"
fi
gh issue comment "$issue" --body "Nightly $day did not pass: $run
$(printf '%s\n' "${problems[@]}")
${who:-}"
