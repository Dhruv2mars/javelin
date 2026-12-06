#!/usr/bin/env bash
# Fails the job when its steps took longer than the job's budget (docs/ci.md, "Budgets").
# The first step of every CI job records JOB_START; this runs as the last step.
set -euo pipefail
budget=${1:?usage: budget.sh SECONDS}
: "${JOB_START:?the first step of the job must record JOB_START}"
took=$(( $(date +%s) - JOB_START ))
echo "job took ${took}s of its ${budget}s budget"
if (( took > budget )); then
  echo "::error title=Over budget::${GITHUB_JOB:-job} took ${took}s, over its ${budget}s budget (docs/ci.md). Make it faster or justify a new budget there."
  exit 1
fi
