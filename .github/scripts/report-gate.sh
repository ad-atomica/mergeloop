#!/usr/bin/env bash
# Report a required gate as a commit status on the pull request's head. The gate exists only on a run that tested
# the change (queued in MergeLoop): an unqueued pull request has no status
# of that name at all, so GitHub and MergeLoop read the check as still expected, never as skipped.
#
#   report-gate.sh <context> <ok|fail> <description>
set -euo pipefail

context=$1
result=$2
description=$3

if [ "$result" = ok ]; then state=success; else state=failure; fi
gh api "repos/${GITHUB_REPOSITORY}/statuses/${HEAD_SHA}" \
  -f state="$state" -f context="$context" -f description="$description" \
  -f target_url="${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}"
