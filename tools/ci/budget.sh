#!/usr/bin/env bash
# Fails the job when its steps took longer than the job's budget (docs/ci.md, "Budgets").
# The first step of every CI job records JOB_START; this runs as the last step.
# A job whose compiled-dependency cache missed (RUST_CACHE_HIT=false: Cargo.lock or the
# toolchain changed, or the cache was evicted) rebuilds every dependency; it is held only to its
# timeout-minutes and says so, and the next run, which restores the cache this one saved, is
# held to the budget again.
set -euo pipefail
budget=${1:?usage: budget.sh SECONDS}
[[ $budget =~ ^[1-9][0-9]*$ ]] || { echo "::error title=Bad budget::budget must be whole seconds, got '$budget'"; exit 1; }
: "${JOB_START:?the first step of the job must record JOB_START}"
took=$(( $(date +%s) - JOB_START ))
echo "job took ${took}s of its ${budget}s budget"
if (( took > budget )); then
  if [[ ${RUST_CACHE_HIT:-} == false ]]; then
    echo "::warning title=Cold cache::${GITHUB_JOB:-job} took ${took}s, over its ${budget}s budget, with a cold dependency cache; held to timeout-minutes only this run (docs/ci.md)."
    exit 0
  fi
  echo "::error title=Over budget::${GITHUB_JOB:-job} took ${took}s, over its ${budget}s budget (docs/ci.md). Make it faster or justify a new budget there."
  exit 1
fi
