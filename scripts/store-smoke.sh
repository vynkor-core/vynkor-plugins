#!/usr/bin/env bash
# Post-release store smoke test (FOUNDATION FND-11).
#
#   scripts/store-smoke.sh [SLUG...]      # default: every plugin in registry.json
#
# In a clean ubuntu:22.04 container: installs the latest kernel (`vyn`) and
# `vynm` from their GitHub releases, `vynm install`s each slug (plus its
# `requires`, read from the installed plugin.json) from the LIVE store,
# starts the kernel and calls `<slug>_status` on every plugin. Catches
# unsigned or mis-signed entries, a broken archive_url, binaries that do not
# start on the release baseline (glibc drift), and plugins that do not answer
# their status action.
#
# A plugin passes when its status action answers: `degraded` health or an
# action error about the bare container (no session bus, no audio device)
# still passes; a failed install, a plugin that does not start or register,
# a timeout or a permission refusal fails. Exit 1 if any failed.
# Nothing on the host is touched; the container is removed afterwards.
#
# Env: IMAGE (default ubuntu:22.04), TIMEOUT_MS per status call (10000),
# SMOKE_DEBUG=1 prints the tail of the kernel log.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
IMAGE=${IMAGE:-ubuntu:22.04}
if [ $# -gt 0 ]; then
  slugs=("$@")
else
  mapfile -t slugs < <(python3 -c '
import json, sys
r = json.load(open(sys.argv[1]))
print("\n".join(k for k in r if k not in ("meta", "revoked")))
' "$ROOT/registry.json")
fi
echo "store-smoke: ${#slugs[@]} plugin(s) in $IMAGE" >&2

docker run --rm -i -e SMOKE_DEBUG="${SMOKE_DEBUG:-}" -e TIMEOUT_MS="${TIMEOUT_MS:-10000}" "$IMAGE" bash -s -- "${slugs[@]}" <<'INNER'
set -uo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null && apt-get install -y -qq curl ca-certificates python3 >/dev/null || { echo "apt failed"; exit 2; }
GH=https://github.com
for t in vynkor/vyn vynkor-manager/vynm; do
  repo=${t%/*} bin=${t#*/}
  curl -fsSL "$GH/vynkor-core/$repo/releases/latest/download/$bin-x86_64-unknown-linux-musl.tar.gz" |
    tar -xz -C /usr/local/bin || { echo "download of $bin failed"; exit 2; }
done
echo "kernel: $(vyn --version)  manager: $(vynm --version)"

T=/smoke
mkdir -p $T/plugins.d $T/data
cat >$T/config.yaml <<EOF
port: 18999
log_level: info
pid_file: $T/vyn.pid
log_file: $T/vyn.log
data_dir: $T/data
socket_path: $T/vyn.sock
tls: false
allow_no_auth: true
plugins_dir: $T/plugins.d
EOF
export VYN_CONFIG=$T/config.yaml

declare -A result=()
installed=()
install_one() {
  local s=$1
  [ -n "${result[$s]+x}" ] && return 0
  if out=$(vynm --config $T/config.yaml install "$s" --yes 2>&1); then
    result[$s]=installed; installed+=("$s")
    local dir; dir=$(dirname "$(sed -n 's/^binary: //p' $T/plugins.d/$s.yaml)")
    for dep in $(python3 -c 'import json,sys; print(" ".join(json.load(open(sys.argv[1])).get("requires", [])))' "$dir/plugin.json"); do
      install_one "$dep"
    done
  else
    result[$s]="FAIL install: $(echo "$out" | tail -1 | cut -c1-160)"
  fi
}
for s in "$@"; do install_one "$s"; done
echo "installed: ${installed[*]}"

# no user namespaces in a default container; this tests the store, not the sandbox
sed -i 's/^sandbox: true/sandbox: false/' $T/plugins.d/*.yaml 2>/dev/null

(vyn start --foreground --config $T/config.yaml >$T/kernel.out 2>&1 &)
for _ in $(seq 1 50); do [ -S $T/vyn.sock ] && break; sleep 0.2; done
[ -S $T/vyn.sock ] || { tail -20 $T/kernel.out; echo "kernel did not start"; exit 2; }
sleep 5

for s in "${installed[@]}"; do
  action="${s//-/_}_status"
  if out=$(vyn call -c $T/config.yaml -t "$TIMEOUT_MS" "$action" '{}' </dev/null 2>&1); then
    health=$(echo "$out" | python3 -c '
import json, sys
try:
    d = json.loads(sys.stdin.read())
    d = d.get("data", d)
    print("ok" if d.get("ok") else "degraded")
except Exception:
    print("answered")' 2>/dev/null)
    result[$s]="ok ($health)"
  elif grep -q "ACTION_ERROR" <<<"$out"; then
    # the plugin runs and answered; what it misses (a session bus, a device)
    # is the container's, not the release's
    result[$s]="ok (answered: $(echo "$out" | tail -1 | sed 's/.*ACTION_ERROR: //' | cut -c1-80))"
  else
    result[$s]="FAIL $action: $(echo "$out" | tail -1 | cut -c1-160)"
  fi
done

fails=0
for s in "$@" $(printf '%s\n' "${installed[@]}" | grep -vxF -f <(printf '%s\n' "$@") || true); do
  r=${result[$s]:-}
  printf '%-14s %s\n' "$s" "$r"
  [[ $r == FAIL* ]] && fails=$((fails+1))
done
[ -n "${SMOKE_DEBUG:-}" ] && sed "s/\x1b\[[0-9;]*m//g" $T/kernel.out | tail -60
if [ $fails -gt 0 ]; then
  echo "--- kernel log (errors) ---"
  sed 's/\x1b\[[0-9;]*m//g' $T/kernel.out | grep -aiE "error|refus|exit" | cut -c1-200 | tail -30
fi
echo "store smoke: $(( ${#result[@]} - fails )) passed, $fails failed"
[ $fails -eq 0 ]
INNER
