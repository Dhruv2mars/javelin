#!/usr/bin/env bash
# The hk pre-push hook: clippy -D warnings (as CI runs it) on the crates this branch changed and
# their dependents, plus the TypeScript typecheck of a touched app. Narrow by design; CI is full.
set -euo pipefail
base=${PRE_PUSH_BASE:-$(git merge-base HEAD origin/main 2>/dev/null || echo main)}
read -r -a sel < <(bun tools/ci/affected.ts --base "$base")
if (( ${#sel[@]} )); then
  echo "clippy ${sel[*]}"
  cargo clippy --locked --all-targets --all-features "${sel[@]}" -- -D warnings
fi
lanes=$(bun tools/ci/affected.ts --base "$base" --json | bun -e 'console.log(JSON.parse(await Bun.stdin.text()).lanes.join(" "))')
for lane in $lanes; do
  case $lane in
    forge) (cd apps/forge && bun check --no-pretty) ;;
    node-cloudflare) (cd tools/node-cloudflare && bun check --no-pretty) ;;
  esac
done
