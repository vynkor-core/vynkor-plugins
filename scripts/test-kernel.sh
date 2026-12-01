#!/usr/bin/env bash
# Throwaway kernel with chosen plugins, for live tests on a dev machine.
#
#   scripts/test-kernel.sh up NAME PLUGIN... [-e PLUGIN:KEY=VALUE]... [--sandbox PLUGIN]... [--sandbox-net PLUGIN]... [--allow PLUGIN:EVENT]...
#   scripts/test-kernel.sh act NAME ACTION ['{"json": "params"}'] [TIMEOUT_MS]
#   scripts/test-kernel.sh logs NAME [LINES]       # kernel log, colours stripped
#   scripts/test-kernel.sh restart NAME            # rebuild + restart, same plugins
#   scripts/test-kernel.sh down NAME               # stop and delete /tmp/vyn-NAME
#
# Everything lives in /tmp/vyn-NAME: config.yaml, plugins.d/, data/, bin/,
# vyn.sock, kernel.out. Plugins are debug builds of this checkout, copied
# with their plugin.json. They run unsandboxed unless --sandbox names them
# (the sandbox needs the plugin.json permissions to be right — test that
# too before shipping); --sandbox-net sandboxes them but keeps the host
# network (`sandbox_network: true`, kernels with that option). --allow
# adds an `allowed_events` entry (kernels with the subscribe allowlist,
# 0.1.4+). Your real
# ~/.config/vyn is never read or touched.
#
# Kernel binary: $VYN_BIN or ~/.local/bin/vyn. Action client: $VYN_ACT,
# ~/.local/bin/vyn-act, or scripts/vyn-act built on first use.
#
# Example:
#   scripts/test-kernel.sh up z home mqtt -e mqtt:MQTT_PLUGIN_BROKER_HOST=127.0.0.1
#   scripts/test-kernel.sh act z home_status
#   scripts/test-kernel.sh down z
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
VYN_BIN=${VYN_BIN:-$HOME/.local/bin/vyn}
export RUSTC_WRAPPER=${RUSTC_WRAPPER-}

die() { echo "test-kernel: $*" >&2; exit 1; }

dir_of() {
  [[ $1 =~ ^[a-z0-9_-]+$ ]] || die "NAME must be [a-z0-9_-]+"
  echo "/tmp/vyn-$1"
}

act_bin() {
  if [ -n "${VYN_ACT:-}" ]; then echo "$VYN_ACT"; return; fi
  if [ -x "$HOME/.local/bin/vyn-act" ]; then echo "$HOME/.local/bin/vyn-act"; return; fi
  cargo build -q --release --manifest-path "$ROOT/scripts/vyn-act/Cargo.toml" >&2
  local t
  t=$(cargo metadata -q --format-version 1 --no-deps --manifest-path "$ROOT/scripts/vyn-act/Cargo.toml" |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
  echo "$t/release/vyn-act"
}

# Builds plugin $1 and copies binary + plugin.json to $2/bin/$1/.
build_plugin() {
  local p=$1 T=$2 manifest="$ROOT/plugins/$1/Cargo.toml"
  [ -f "$manifest" ] || die "no plugin at plugins/$p"
  echo "building $p..." >&2
  cargo build -q --manifest-path "$manifest" </dev/null || die "build of $p failed"
  local bin target
  # Workspace metadata is large: hand it over on stdin, not argv.
  read -r target bin < <(cargo metadata -q --format-version 1 --no-deps --manifest-path "$manifest" |
    python3 -c '
import json, sys
meta, manifest = json.load(sys.stdin), sys.argv[1]
pkg = next(p for p in meta["packages"] if p["manifest_path"] == manifest)
print(meta["target_directory"], next(t["name"] for t in pkg["targets"] if "bin" in t["kind"]))
' "$manifest")
  [ -n "${bin:-}" ] || die "no binary target in plugins/$p"
  mkdir -p "$T/bin/$p"
  command cp -f "$target/debug/$bin" "$T/bin/$p/$bin" || die "no build output for $p"
  command cp -f "$ROOT/plugins/$p/plugin.json" "$T/bin/$p/"
  echo "$T/bin/$p/$bin"
}

start_kernel() {
  local T=$1
  command rm -f "$T/vyn.sock" "$T/vyn.pid"
  ("$VYN_BIN" start --foreground --config "$T/config.yaml" >"$T/kernel.out" 2>&1 &)
  for _ in $(seq 1 50); do
    [ -S "$T/vyn.sock" ] && break
    sleep 0.2
  done
  [ -S "$T/vyn.sock" ] || { tail -20 "$T/kernel.out" >&2; die "kernel did not start"; }
  # Give plugins a moment to register, then report who did.
  sleep "${WAIT_REGISTER:-3}"
  sed 's/\x1b\[[0-9;]*m//g' "$T/kernel.out" | grep -a "plugin registered\|reject\|ERROR" | cut -c1-200 | tail -20 || true
}

stop_kernel() {
  local T=$1 pid
  pid=$(cat "$T/vyn.pid" 2>/dev/null || true)
  [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
  # Fallback when the pid file was not written.
  for p in $(pgrep -f "start --foreground --config $T/config.yaml" || true); do kill "$p" 2>/dev/null || true; done
  for _ in $(seq 1 25); do
    pgrep -f "start --foreground --config $T/config.yaml" >/dev/null || return 0
    sleep 0.2
  done
}

cmd=${1:-}; shift || true
case "$cmd" in
  up)
    [ $# -ge 2 ] || die "usage: up NAME PLUGIN... [-e PLUGIN:KEY=VALUE]... [--sandbox PLUGIN]... [--sandbox-net PLUGIN]... [--allow PLUGIN:EVENT]..."
    name=$1; shift; T=$(dir_of "$name")
    [ -x "$VYN_BIN" ] || die "no kernel binary at $VYN_BIN (set VYN_BIN)"
    plugins=(); declare -A envs=(); declare -A sandboxed=(); declare -A sandbox_net=(); declare -A allows=()
    while [ $# -gt 0 ]; do
      case "$1" in
        -e) [[ ${2:-} == *:*=* ]] || die "-e wants PLUGIN:KEY=VALUE"
            envs[${2%%:*}]+="  - ${2#*:}"$'\n'; shift 2 ;;
        --sandbox) sandboxed[${2:?}]=1; shift 2 ;;
        --sandbox-net) sandboxed[${2:?}]=1; sandbox_net[$2]=1; shift 2 ;;
        --allow) [[ ${2:-} == *:* ]] || die "--allow wants PLUGIN:EVENT"
            allows[${2%%:*}]+="  - ${2#*:}"$'\n'; shift 2 ;;
        *) plugins+=("$1"); shift ;;
      esac
    done
    [ -d "$T" ] && stop_kernel "$T"
    mkdir -p "$T/plugins.d" "$T/data" "$T/bin"
    command rm -f "$T"/plugins.d/*.yaml
    cat >"$T/config.yaml" <<EOF
port: ${PORT:-$((18000 + RANDOM % 1000))}
log_level: debug
pid_file: $T/vyn.pid
log_file: $T/vyn.log
data_dir: $T/data
socket_path: $T/vyn.sock
tls: false
allow_no_auth: true
plugins_dir: $T/plugins.d
EOF
    for p in "${plugins[@]}"; do
      bin=$(build_plugin "$p" "$T") || exit 1
      sb=false; [ -n "${sandboxed[$p]:-}" ] && sb=true
      {
        echo "id: $p"
        echo "binary: $bin"
        echo "restart: never"
        echo "sandbox: $sb"
        if [ -n "${sandbox_net[$p]:-}" ]; then echo "sandbox_network: true"; fi
        if [ -n "${envs[$p]:-}" ]; then echo "env:"; printf '%s' "${envs[$p]}"; fi
        if [ -n "${allows[$p]:-}" ]; then echo "allowed_events:"; printf '%s' "${allows[$p]}"; fi
      } >"$T/plugins.d/$p.yaml"
      chmod 600 "$T/plugins.d/$p.yaml"
    done
    printf '%s\n' "${plugins[@]}" >"$T/plugins.list"
    start_kernel "$T"
    echo "up: $T (VYN_SOCKET_PATH=$T/vyn.sock)"
    ;;
  act)
    [ $# -ge 2 ] || die "usage: act NAME ACTION [JSON] [TIMEOUT_MS]"
    T=$(dir_of "$1")
    [ -S "$T/vyn.sock" ] || die "$1 is not up"
    params=${3:-'{}'}
    VYN_SOCKET_PATH="$T/vyn.sock" "$(act_bin)" "$2" "$params" "${4:-10000}" </dev/null
    echo
    ;;
  logs)
    T=$(dir_of "${1:?usage: logs NAME [LINES]}")
    sed 's/\x1b\[[0-9;]*m//g' "$T/kernel.out" | tail -n "${2:-40}"
    ;;
  restart)
    T=$(dir_of "${1:?usage: restart NAME}")
    [ -f "$T/plugins.list" ] || die "$1 was never up"
    stop_kernel "$T"
    while read -r p; do build_plugin "$p" "$T" >/dev/null; done <"$T/plugins.list"
    start_kernel "$T"
    ;;
  down)
    T=$(dir_of "${1:?usage: down NAME}")
    [ -d "$T" ] || exit 0
    stop_kernel "$T"
    command rm -rf "$T"
    echo "down: $T removed"
    ;;
  *)
    sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'
    [ -z "$cmd" ] || exit 1
    ;;
esac
