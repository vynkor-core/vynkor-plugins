#!/usr/bin/env bash
# Sign an unsigned CI release build, publish it to the store and open the
# registry PR (FND-06). release.yml runs it after a build from develop; by hand
# it does the same with the key on this machine.
#
# Usage:
#   scripts/sign-and-publish.sh --run <run-id> [--dry-run] [--no-pr]
#   scripts/sign-and-publish.sh --dir <build dir> [--dry-run] [--no-pr]
#
#   --run      download artifact release-<run-id> of a release.yml run (gh)
#   --dir      use a local build (registry.json + dist/), e.g. one made with
#              scripts/release-all.sh in the vynkor-release image
#   --dry-run  sign into the work dir and run publish-r2.sh --dry-run; no PR
#   --no-pr    publish, but do not open the registry PR
#   --target   macos/aarch64 or macos/x86_64: a Mac store, which has its own
#              registry and no mirror in git, so no PR. Use it with --dir
#   --push-branch  push the registry branch and leave opening the PR to a person
#
# Env:
#   VYNKOR_SIGNING_KEY      the seed itself, for CI; gpg is not used then
#   VYNKOR_SIGNING_KEY_GPG  encrypted seed (default ~/.sign/vynkor_sign.gpg);
#                           gpg asks for its passphrase
#   VYNKOR_SIGN_PASSFILE    optional passphrase file for unattended runs
#   PINNED_PUBKEYS          keys the signer may use (sign-release.py)
#   R2_* / PUBLIC_BASE_URL  from .env, as publish-r2.sh
#
# Steps: fetch the build, fetch the live registry, check the build against
# it and sign the new entries (scripts/sign-release.py, seed piped from gpg),
# copy registry.json + dist/ into this checkout, publish-r2.sh, registry PR.
# Run it from a clean checkout of origin/develop: it overwrites registry.json
# and dist/ here.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
[[ -f "$REPO_ROOT/.env" ]] && set -a && source "$REPO_ROOT/.env" && set +a
: "${PUBLIC_BASE_URL:=https://dl.vynkor.win}"
KEY_GPG="${VYNKOR_SIGNING_KEY_GPG:-$HOME/.sign/vynkor_sign.gpg}"

run="" dir="" dry="" pr=1 target=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --run) run="$2"; shift 2 ;;
        --dir) dir="$2"; shift 2 ;;
        --dry-run) dry=1; shift ;;
        --no-pr) pr=0; shift ;;
        --push-branch) pr=branch; shift ;;
        --target) target="$2"; pr=0; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
[[ -n "$run" || -n "$dir" ]] || { echo "need --run <id> or --dir <path>" >&2; exit 2; }
[[ -z "$run" || -z "$dir" ]] || { echo "--run and --dir are exclusive" >&2; exit 2; }
case "$target" in
    ""|macos/aarch64|macos/x86_64) ;;
    *) echo "unknown target: $target" >&2; exit 2 ;;
esac
[[ -z "$target" || -n "$dir" ]] || { echo "--target needs --dir" >&2; exit 2; }
[[ -n "${VYNKOR_SIGNING_KEY:-}" || -f "$KEY_GPG" ]] || { echo "no encrypted key at $KEY_GPG" >&2; exit 1; }

mkdir -p "${XDG_CACHE_HOME:-$HOME/.cache}"
work="$(mktemp -d "${XDG_CACHE_HOME:-$HOME/.cache}/vynkor-sign.XXXXXX")"
trap 'rm -rf "$work"' EXIT

wipe=0 label="manual build"
if [[ -n "$run" ]]; then
    echo "==> downloading artifact release-$run"
    gh run download "$run" -R vynkor-core/vynkor-plugins -n "release-$run" -D "$work/build"
    label="run $run"
else
    mkdir -p "$work/build"
    cp -r "$dir/registry.json" "$dir/dist" "$work/build/"
    if [[ -f "$dir/release-info.json" ]]; then
        cp "$dir/release-info.json" "$work/build/"
        label="run $(jq -r .run "$dir/release-info.json")"
    fi
fi
if [[ -f "$work/build/release-info.json" ]]; then
    wipe=$(jq -r 'if .wipe then 1 else 0 end' "$work/build/release-info.json")
    slugs=$(jq -r '.slugs // ""' "$work/build/release-info.json")
    label="$label (${slugs:-all plugins})"
fi

echo "==> fetching the live registry"
live_url="${PUBLIC_BASE_URL%/}/${target:+$target/}registry.json"
code=$(curl -sS -A vynkor-release/1.0 -o "$work/live.json" -w '%{http_code}' "$live_url")
if [[ "$code" == 404 && -n "$target" ]]; then
    echo "    none yet: the first release for $target"
    echo '{}' > "$work/live.json"
elif [[ "$code" != 200 ]]; then
    echo "$live_url answered $code" >&2
    exit 1
fi

sign_args=(--live "$work/live.json")
[[ $wipe == 1 ]] && sign_args+=(--wipe)
[[ -n "${SIGN_ALLOW_UNPINNED:-}" ]] && sign_args+=(--allow-unpinned)
gpg_args=(--batch --quiet --decrypt)
[[ -n "${VYNKOR_SIGN_PASSFILE:-}" ]] && gpg_args=(--pinentry-mode loopback --passphrase-file "$VYNKOR_SIGN_PASSFILE" "${gpg_args[@]}")

echo "==> checking and signing"
# set -o pipefail: a wrong passphrase fails gpg and the pipeline
seed() {
    if [[ -n "${VYNKOR_SIGNING_KEY:-}" ]]; then
        printf '%s' "$VYNKOR_SIGNING_KEY"
    else
        gpg "${gpg_args[@]}" "$KEY_GPG"
    fi
}
seed | python3 "$REPO_ROOT/scripts/sign-release.py" "${sign_args[@]}" "$work/build"
unset VYNKOR_SIGNING_KEY

echo "==> copying the signed build into $REPO_ROOT"
rm -rf "$REPO_ROOT/dist"
cp -r "$work/build/dist" "$REPO_ROOT/dist"
cp "$work/build/registry.json" "$REPO_ROOT/registry.json"

publish_args=()
[[ -n "$target" ]] && publish_args+=(--target "$target")
[[ -n "$dry" ]] && publish_args+=(--dry-run)
[[ $wipe == 1 ]] && publish_args+=(--wipe)
"$REPO_ROOT/scripts/publish-r2.sh" "${publish_args[@]}"

if [[ -n "$dry" || $pr == 0 ]]; then
    echo "==> no registry PR"
    exit 0
fi

echo "==> registry PR"
branch="release/registry-$(date -u +%Y%m%d-%H%M%S)"
cd "$REPO_ROOT"
git fetch -q origin develop
# develop may have got another registry.json while the build ran
git checkout -q -- registry.json
git switch -q -c "$branch" origin/develop
cp "$work/build/registry.json" registry.json
git add registry.json
git commit -q -m "chore(release): registry after $label"
git push -q -u origin "$branch"
if [[ $pr == branch ]]; then
    echo "==> open the PR: https://github.com/vynkor-core/vynkor-plugins/compare/develop...$branch?expand=1"
    exit 0
fi
gh pr create --base develop --head "$branch" \
    --title "chore(release): registry after $label" \
    --body "Mirror of the registry.json published to the store ($label), signed on the maintainer machine with scripts/sign-and-publish.sh."
