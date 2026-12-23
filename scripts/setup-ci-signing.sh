#!/usr/bin/env bash
# Let GitHub sign plugin releases: puts the signing key and the R2 credentials
# into the environment `release` of this repository. Run it once, by hand, on the
# machine that has the key; gpg asks for its passphrase, or VYNKOR_SIGN_PASSFILE
# names a file with it.
#
#   scripts/setup-ci-signing.sh            set everything
#   scripts/setup-ci-signing.sh --remove   take the secrets out again
#
# Only runs of the branch develop can use that environment. Nothing is printed or
# written to disk; GitHub never shows a secret again. The key on this machine
# stays the master copy.
set -euo pipefail

repo=vynkor-core/vynkor-plugins
env=release
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
key_gpg="${VYNKOR_SIGNING_KEY_GPG:-$HOME/.sign/vynkor_sign.gpg}"
env_file="${ENV_FILE:-$root/.env}"
# the public half pinned in vynm (scripts/sign-release.py)
store_key="$(sed -n 's/^STORE_KEY = "\(.*\)"/\1/p' "$root/scripts/sign-release.py")"
names=(VYNKOR_SIGNING_KEY R2_ACCOUNT_ID R2_ACCESS_KEY_ID R2_SECRET_ACCESS_KEY R2_BUCKET)

if [[ "${1:-}" == --remove ]]; then
    for n in "${names[@]}"; do gh secret delete "$n" -R "$repo" -e "$env" || true; done
    exit 0
fi

[[ -f "$key_gpg" ]] || { echo "no encrypted key at $key_gpg" >&2; exit 1; }
[[ -f "$env_file" ]] || { echo "no $env_file with the R2 credentials (or set ENV_FILE)" >&2; exit 1; }
set -a; source "$env_file"; set +a
: "${R2_BUCKET:=vynkor-plugins}"
for n in "${names[@]:1}"; do [[ -n "${!n:-}" ]] || { echo "$n is not in $env_file" >&2; exit 1; }; done

export GPG_TTY="${GPG_TTY:-$(tty || true)}"
gpg_args=(--quiet --decrypt)
[[ -n "${VYNKOR_SIGN_PASSFILE:-}" ]] && gpg_args=(--batch --pinentry-mode loopback --passphrase-file "$VYNKOR_SIGN_PASSFILE" "${gpg_args[@]}")
seed="$(gpg "${gpg_args[@]}" "$key_gpg" | tr -d '[:space:]')"
public="$(printf '%s' "$seed" | python3 -c '
import sys
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
key = Ed25519PrivateKey.from_private_bytes(bytes.fromhex(sys.stdin.read()))
print(key.public_key().public_bytes_raw().hex())')"
[[ "$public" == "$store_key" ]] || { echo "this is not the store key ($public)" >&2; exit 1; }

echo "==> environment $env: only the branch develop"
gh api -X PUT "repos/$repo/environments/$env" --input - >/dev/null <<'JSON'
{"deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}}
JSON
policies="repos/$repo/environments/$env/deployment-branch-policies"
gh api "$policies" -q '.branch_policies[] | select(.name != "develop") | .id' |
    while read -r id; do gh api -X DELETE "$policies/$id"; done
if [[ -z "$(gh api "$policies" -q '.branch_policies[] | select(.name == "develop") | .id')" ]]; then
    gh api -X POST "$policies" -f name=develop -f type=branch >/dev/null
fi

echo "==> secrets"
printf '%s' "$seed" | gh secret set VYNKOR_SIGNING_KEY -R "$repo" -e "$env"
unset seed
for n in "${names[@]:1}"; do printf '%s' "${!n}" | gh secret set "$n" -R "$repo" -e "$env"; done
echo "done. Release: gh workflow run release.yml -R $repo -f plugins=\"notify\""
