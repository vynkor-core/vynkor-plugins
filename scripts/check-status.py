#!/usr/bin/env python3
"""Every plugin declares `<slug>_status` (dashes become underscores).

`vyn status` (kernel 0.1.7+) calls it on each running plugin for the HEALTH
column. The answer is a JSON object; the plugin counts as healthy unless it
has `"ok": false`, `"healthy": false` or a `checks` entry with `"ok": false`
(`{"ok": bool, "version": "...", "checks": [{"name", "ok", "detail"}]}`).
See vynkor docs/FOUNDATION.md, FND-08.

LEGACY lists plugins that predate the rule. It may only shrink: a plugin
in it that declares the action fails the check until it is removed here.
"""

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
LEGACY = {
    "agent", "ai", "automations", "calendar", "chats", "clipboard",
    "contacts", "email", "filesystem", "github", "indexer", "launcher",
    "library", "notes", "notify", "scheduler", "search", "secrets", "stt",
    "sync", "sync-client", "system", "telegram-bot", "tts", "vector-db",
}


def main():
    failures = 0
    count = 0
    for pj in sorted(ROOT.glob("plugins/*/plugin.json")):
        slug = pj.parent.name
        count += 1
        m = json.loads(pj.read_text(encoding="utf-8"))
        names = {a if isinstance(a, str) else a.get("name") for a in m.get("actions", [])}
        want = slug.replace("-", "_") + "_status"
        if want in names and slug in LEGACY:
            failures += 1
            print(f"{slug}: declares {want} now; remove it from LEGACY in scripts/check-status.py")
        elif want not in names and slug not in LEGACY:
            failures += 1
            print(f"{slug}: declares no {want} action (FND-08): add one to plugins/{slug}/plugin.json and the plugin")
    for slug in sorted(LEGACY):
        if not (ROOT / "plugins" / slug / "plugin.json").exists():
            failures += 1
            print(f"{slug}: in LEGACY but not a plugin here; remove it")
    if failures:
        print(f"{failures} status-action problem(s)", file=sys.stderr)
        return 1
    print(f"status actions ok: {count} plugins, {len(LEGACY)} legacy")
    return 0


if __name__ == "__main__":
    sys.exit(main())
