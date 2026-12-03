#!/usr/bin/env bash
# Nightly smoke test (PLANS INF-09): every plugin that runs without
# hardware, accounts or network is built, booted on a real kernel and asked
# one cheap read action. A plugin that fails to register, crashes, or
# answers with an error fails the run.
#
#   VYN_BIN=/path/to/vyn scripts/nightly-e2e.sh            # all cases
#   VYN_BIN=... scripts/nightly-e2e.sh notes tasks         # some
#
# One throwaway kernel per case (scripts/test-kernel.sh), so a crash in one
# plugin can't hide or cause another's result. Dependencies from
# plugin.json `requires` are started alongside.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TK="$ROOT/scripts/test-kernel.sh"
export WAIT_REGISTER=${WAIT_REGISTER:-8}
export RUSTC_WRAPPER=${RUSTC_WRAPPER-}

# The action client from this checkout (an installed one may predate
# VYN_ACT_PERMISSIONS).
if [ -z "${VYN_ACT:-}" ]; then
  cargo build -q --release --manifest-path "$ROOT/scripts/vyn-act/Cargo.toml" || exit 1
  VYN_ACT=$(cargo metadata -q --format-version 1 --no-deps --manifest-path "$ROOT/scripts/vyn-act/Cargo.toml" |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/vyn-act
  export VYN_ACT
fi

# plugin | action | params | extra plugins, test-kernel args, and
# act:VAR=VALUE env for the action client (e.g. VYN_ACT_PERMISSIONS for
# permission-gated actions)
# (notes/contacts/scheduler/automations/calendar keep their data in
# `database` without declaring it in `requires`)
CASES=$(cat <<'CASES'
database    | database_status  | {}            | -e database:DATABASE_PLUGIN_DATA_DIR=@DATA@/db
notes       | note_list        | {}            | database -e database:DATABASE_PLUGIN_DATA_DIR=@DATA@/db
tasks       | tasks_status     | {}            |
calendar    | event_list       | {}            | database -e database:DATABASE_PLUGIN_DATA_DIR=@DATA@/db -e calendar:CALENDAR_PLUGIN_NOTIFY=false
contacts    | contact_list     | {}            | database -e database:DATABASE_PLUGIN_DATA_DIR=@DATA@/db
scheduler   | schedule_list    | {}            | database -e database:DATABASE_PLUGIN_DATA_DIR=@DATA@/db
metrics     | metrics_status   | {}            |
automations | rule_list        | {}            | database -e database:DATABASE_PLUGIN_DATA_DIR=@DATA@/db
uptime      | uptime_status    | {}            |
rss         | rss_status       | {}            |
network     | network_status   | {}            |
agent       | tools_list       | {}            |
chats       | chat_sessions_list | {}          | -e chats:CHATS_DATA_DIR=@DATA@/chats
secrets     | secret_list      | {}            | -e secrets:SECRETS_PLUGIN_DATA_DIR=@DATA@/secrets -e secrets:SECRETS_PLUGIN_MASTER_KEY=00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff act:VYN_ACT_PERMISSIONS=PERMISSION_SECRETS
CASES
)

# requires of a plugin, recursively, deps first.
deps() {
  python3 - "$ROOT" "$1" <<'PY'
import json, sys
root, start = sys.argv[1], sys.argv[2]
seen, order = set(), []
def walk(p):
    if p in seen: return
    seen.add(p)
    try:
        m = json.load(open(f"{root}/plugins/{p}/plugin.json"))
    except FileNotFoundError:
        return
    for d in m.get("requires", []):
        walk(d)
    order.append(p)
walk(start)
print(" ".join(order))
PY
}

want=" $* "
pass=0; fail=0; failed=()
while IFS='|' read -r plugin action params extra; do
  trim() { sed "s/^[[:space:]]*//;s/[[:space:]]*$//" <<<"$1"; }
  plugin=$(trim "$plugin"); action=$(trim "$action"); params=$(trim "$params")
  [ -z "$plugin" ] && continue
  [ $# -gt 0 ] && [[ $want != *" $plugin "* ]] && continue
  name="e2e-${plugin//[^a-z0-9]/}"
  data="/tmp/vyn-$name/data"
  extra=${extra//@DATA@/$data}
  # Bare words in `extra` are more plugins; `-e`/`--x` args pass through.
  more=(); args=(); act_env=(); read -ra words <<<"$extra"
  for ((i = 0; i < ${#words[@]}; i++)); do
    w=${words[$i]}
    if [[ $w == act:* ]]; then act_env+=("${w#act:}")
    elif [[ $w == -* ]]; then args+=("$w" "${words[$((i + 1))]}"); i=$((i + 1)); else more+=("$w"); fi
  done
  # shellcheck disable=SC2046 # word-split the dependency list
  if ! up=$("$TK" up "$name" "${more[@]}" $(deps "$plugin") "${args[@]}" 2>&1); then
    echo "FAIL $plugin: kernel/plugin did not come up"; echo "$up" | tail -5
    fail=$((fail + 1)); failed+=("$plugin"); "$TK" down "$name" >/dev/null 2>&1; continue
  fi
  out=$(env "${act_env[@]}" "$TK" act "$name" "$action" "$params" 20000 2>&1)
  if grep -q "status=1 " <<<"$out"; then
    echo "ok   $plugin $action"
    pass=$((pass + 1))
  else
    echo "FAIL $plugin $action"
    echo "$out" | head -5
    "$TK" logs "$name" 30 | grep -iE "error|panic|exit" | tail -10
    fail=$((fail + 1)); failed+=("$plugin")
  fi
  "$TK" down "$name" >/dev/null 2>&1
done <<<"$CASES"

echo "nightly e2e: $pass passed, $fail failed${failed:+ (${failed[*]})}"
[ "$fail" -eq 0 ]
