#!/usr/bin/env bash
# Build and test plugins natively on a Mac: scripts/check-macos.sh [plugin...]
# Every plugin runs even if one fails; the summary and the exit code tell.
set -uo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -s)" == Darwin ]] || { echo "run this on a Mac" >&2; exit 2; }
# opus asks for a CMake older than CMake 4 agrees to be
export LIBOPUS_STATIC=1 LIBOPUS_NO_PKG=1 CMAKE_POLICY_VERSION_MINIMUM=3.5
plugins=("$@")
if [[ ${#plugins[@]} -eq 0 ]]; then
  for dir in plugins/*/; do
    [[ -f "$dir/Cargo.toml" ]] && plugins+=("$(basename "$dir")")
  done
fi
log=$(mktemp)
failed=()
for p in "${plugins[@]}"; do
  # --test-threads=1: see ci.yml, several suites share process env
  if cargo clippy --manifest-path "plugins/$p/Cargo.toml" --all-targets -- -D warnings >"$log" 2>&1 &&
     cargo test --manifest-path "plugins/$p/Cargo.toml" -- --test-threads=1 >"$log" 2>&1; then
    echo "ok      $p ($(grep -c '\.\.\. ok$' "$log") tests)"
  else
    echo "FAILED  $p"
    grep -E '^(error|warning: unused)|^  *--> |panicked|\.\.\. FAILED|assertion|left:|right:' "$log" | head -40
    failed+=("$p")
  fi
done
echo "${#plugins[@]} plugins, ${#failed[@]} failed: ${failed[*]:-none}"
[[ ${#failed[@]} -eq 0 ]]
