#!/usr/bin/env bash
# Post the nightly Mission Control responsiveness numbers as ONE comment on the
# "CI Health" issue, with each metric's change since the previous nightly
# comment. Never edits the issue body: DiskCleanupWeekly owns its "Latest".
# Needs GH_TOKEN, GH_REPO and the GITHUB_* run variables; run from web/ after
# `npm run test:perf`. DRY_RUN=1 prints the comment instead of posting it.
set -euo pipefail

title="CI Health"
issue=$(gh issue list --state all --search "in:title \"$title\"" --json number,title \
  --jq "[.[] | select(.title == \"$title\")] | sort_by(.number) | first | .number // empty")
if [[ -z $issue ]]; then
  echo "::error::no issue titled '$title'" >&2
  exit 1
fi

previous=$(mktemp)
# One JSON string per matching comment, oldest first; the last is the newest.
gh api --paginate "repos/$GH_REPO/issues/$issue/comments?per_page=100" \
  --jq '.[] | select(.body | contains("<!-- perf-results")) | .body | @json' \
  | tail -n 1 | jq -r '. // empty' >"$previous"

run="$GITHUB_SERVER_URL/$GH_REPO/actions/runs/$GITHUB_RUN_ID"
node tests/perf/summarize.mjs --markdown perf-results/comment.md --previous "$previous" --run "$run" >/dev/null
if [[ ${DRY_RUN:-} == 1 ]]; then
  cat perf-results/comment.md
else
  gh issue comment "$issue" --body-file perf-results/comment.md
fi
