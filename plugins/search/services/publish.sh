#!/usr/bin/env bash
# Offer the services of this checkout on the plugin's page in every app.
#
#   plugins/search/services/publish.sh
#
# Names, words, links and the order: edit services.json, merge, run this. A new service
# also needs its wiring in plugin.json (`x-choices`) and a plugin that knows its API.
# gpg asks for the passphrase of the app's update key; the key never goes to CI.
# Env: R2_ACCOUNT_ID, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY;
# VYNKOR_UPDATE_KEY_GPG (~/.sign/vynkor_update.gpg); VYNKOR_UPDATE_PASSFILE: a file with
# the passphrase, for a run without questions.
# Needs rclone, python3 with cryptography.
set -euo pipefail
[[ $# -eq 0 ]] || { sed -n '2,/^set/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }
: "${R2_ACCOUNT_ID:?}" "${R2_ACCESS_KEY_ID:?}" "${R2_SECRET_ACCESS_KEY:?}"
key=${VYNKOR_UPDATE_KEY_GPG:-$HOME/.sign/vynkor_update.gpg}
[[ -f $key ]] || { echo "error: no encrypted key at $key" >&2; exit 1; }
here=$(cd "$(dirname "$0")" && pwd)
[[ -z $(git -C "$here" status --porcelain -- .. ) ]] || {
  echo "error: the plugin has changes that are not committed" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gpg_args=(--quiet --decrypt)
[[ -z ${VYNKOR_UPDATE_PASSFILE:-} ]] ||
  gpg_args=(--batch --pinentry-mode loopback --passphrase-file "$VYNKOR_UPDATE_PASSFILE" "${gpg_args[@]}")
gpg "${gpg_args[@]}" "$key" | python3 "$here/sign.py" "$work/search.json"

export RCLONE_CONFIG_R2_TYPE=s3 RCLONE_CONFIG_R2_PROVIDER=Cloudflare
export RCLONE_CONFIG_R2_ACCESS_KEY_ID="$R2_ACCESS_KEY_ID" RCLONE_CONFIG_R2_SECRET_ACCESS_KEY="$R2_SECRET_ACCESS_KEY"
export RCLONE_CONFIG_R2_ENDPOINT="https://$R2_ACCOUNT_ID.r2.cloudflarestorage.com" RCLONE_CONFIG_R2_NO_CHECK_BUCKET=true
rclone copyto "$work/search.json" "r2:${R2_BUCKET:-vynkor-plugins}/desktop/choices/search.json" \
  --header-upload "Cache-Control: no-cache" --header-upload "Content-Type: application/json"
echo "published: https://dl.vynkor.win/desktop/choices/search.json"
