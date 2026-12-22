#!/usr/bin/env bash
# Build an isolated unsigned preview. Signing and publishing are separate.
set -euo pipefail
[[ $# -eq 1 && "$(uname -s)" == Darwin ]] || { printf 'usage on macOS: %s <new output directory>\n' "$0" >&2; exit 2; }
repo=$(cd "$(dirname "$0")/.." && pwd)
out=$1
[[ ! -e "$out" ]] || { printf 'Output directory already exists.\n' >&2; exit 1; }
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

# Base Desktop services, with the task reminder chain.
for plugin in secrets database network ai vector-db agent chats scheduler tasks notify; do
  name=$(jq -er --arg p "$plugin" '.[$p].name' "$repo/scripts/registry-meta.json")
  description=$(jq -er --arg p "$plugin" '.[$p].description' "$repo/scripts/registry-meta.json")
  category=$(jq -r --arg p "$plugin" '.[$p].category // ""' "$repo/scripts/registry-meta.json")
  tags=$(jq -r --arg p "$plugin" '.[$p].tags // [] | join(",")' "$repo/scripts/registry-meta.json")
  "$repo/scripts/package.sh" "$plugin" "$name" "$description" --category "$category" --tags "$tags" --status beta
done
