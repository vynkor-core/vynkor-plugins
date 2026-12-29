#!/usr/bin/env bash
# Build an isolated unsigned preview. Signing and publishing are separate.
set -euo pipefail
[[ $# -eq 1 && "$(uname -s)" == Darwin ]] || { printf 'usage on macOS: %s <new output directory>\n' "$0" >&2; exit 2; }
repo=$(cd "$(dirname "$0")/.." && pwd)
out=$1
[[ ! -e "$out" ]] || { printf 'Output directory already exists.\n' >&2; exit 1; }

# Everything the Linux store has, except what needs the Sherpa libraries next to it
# (Desktop on a Mac has its own voice) and `phone`, which is not published.
skipped=(phone speech stt tts daemon)
plugins=()
while IFS= read -r plugin; do
  [[ " ${skipped[*]} " == *" $plugin "* ]] || plugins+=("$plugin")
done < <(jq -r 'keys[] | select(startswith("_") | not)' "$repo/scripts/registry-meta.json")
for plugin in "${plugins[@]}"; do
  manifest="$repo/plugins/$plugin/plugin.json"
  jq -e --arg p "$plugin" '.plugin_id == $p and (.binary | type == "string")' "$manifest" >/dev/null
  deps=$(jq -r '(.requires // [])[]' "$manifest")
  for dep in $deps; do
    if [[ " ${plugins[*]} " != *" $dep "* ]]; then
      printf 'Missing dependency for %s in macOS preview: %s\n' "$plugin" "$dep" >&2
      exit 1
    fi
  done
done

mkdir -p "$out"
export VYNKOR_PACKAGE_OUTPUT_DIR
VYNKOR_PACKAGE_OUTPUT_DIR=$(cd "$out" && pwd)
export VYNKOR_MACOS_PACKAGE_ARCH
VYNKOR_MACOS_PACKAGE_ARCH=$(uname -m)
case "$VYNKOR_MACOS_PACKAGE_ARCH" in
  arm64|x86_64) ;;
  *) printf 'Unsupported Mac architecture.\n' >&2; exit 1 ;;
esac
unset VYNKOR_SIGNING_KEY_HEX VYNKOR_SIGNING_KEY_FILE
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"

for plugin in "${plugins[@]}"; do
  name=$(jq -er --arg p "$plugin" '.[$p].name' "$repo/scripts/registry-meta.json")
  description=$(jq -er --arg p "$plugin" '.[$p].description' "$repo/scripts/registry-meta.json")
  category=$(jq -r --arg p "$plugin" '.[$p].category // ""' "$repo/scripts/registry-meta.json")
  tags=$(jq -r --arg p "$plugin" '.[$p].tags // [] | join(",")' "$repo/scripts/registry-meta.json")
  "$repo/scripts/package.sh" "$plugin" "$name" "$description" --category "$category" --tags "$tags" --status beta
done

jq -e --args \
  '(del(.meta, .revoked) | keys) == ($ARGS.positional | sort)' \
  "${plugins[@]}" < "$VYNKOR_PACKAGE_OUTPUT_DIR/registry.json" >/dev/null
