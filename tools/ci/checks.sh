#!/usr/bin/env bash
# The small checks, in one job that runs every check and then lists every failure
# (docs/ci.md). Each check is a command; none stops the others.
set -uo pipefail
cd "$(dirname "$0")/../.."
failed=()
summary=${GITHUB_STEP_SUMMARY:-/dev/null}
echo "| Check | Result | Seconds |" >> "$summary"
echo "|---|---|---|" >> "$summary"
check() { # NAME COMMAND...
  local name=$1; shift
  local start=$SECONDS
  echo "::group::$name"
  "$@"
  local code=$?
  echo "::endgroup::"
  local took=$((SECONDS - start))
  if (( code == 0 )); then echo "ok      $name (${took}s)"; echo "| $name | ok | $took |" >> "$summary"
  else echo "FAILED  $name (exit $code, ${took}s)"; echo "| $name | **failed** ($code) | $took |" >> "$summary"; failed+=("$name"); fi
}
ts() { # DIR: the TypeScript checks for one package
  (cd "$1" && bun install --frozen-lockfile --silent && bun check --no-pretty && bun fmt --check .)
}

check "cargo fmt (workspace)" cargo fmt --all -- --check
for manifest in tools/native-packaging/Cargo.toml tools/storage-bench/Cargo.toml tools/layer-bench/Cargo.toml; do
  [[ -f $manifest ]] && check "cargo fmt ($manifest)" cargo fmt --manifest-path "$manifest" -- --check
done
check "cargo deny (licenses, advisories, bans, sources)" cargo deny --all-features check
check "actionlint (workflows)" actionlint
check "CI budgets declared (tools/ci/budgets.ts)" bun tools/ci/budgets.ts
check "tools/ci tests" bash -c 'cd tools/ci && bun test'
check "CI workflow validator tests (git shim first)" bash -c 'cd tools/ci-validate && bun install --frozen-lockfile --silent && PATH="$GIT_SHIM:$PATH" bun test && test ! -e "$GIT_SHIM/invoked"'
check "TypeScript: apps/forge (check, fmt)" ts apps/forge
check "TypeScript: tools/node-cloudflare (check, fmt)" ts tools/node-cloudflare
check "TypeScript: lint (oxlint)" bunx --bun oxlint@1 -c .oxlintrc.json --deny-warnings apps/forge tools/node-cloudflare tools/ci-validate tools/ci tools/acceptance tools/ci-audit tools/workspace-probe packages

if (( ${#failed[@]} )); then
  printf '\n%s check(s) failed:\n' "${#failed[@]}"; printf '  - %s\n' "${failed[@]}"
  exit 1
fi
echo "every check passed"
