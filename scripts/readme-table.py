#!/usr/bin/env python3
"""Write the plugin list in README.md from registry-meta.json; --check only compares."""
import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
BEGIN, END = "<!-- plugins:begin (scripts/readme-table.py) -->", "<!-- plugins:end -->"
GROUPS = [
    ("Assistant and voice", ("ai", "voice", "audio")),
    ("Everyday", ("productivity", "integration")),
    ("Desktop and media", ("desktop", "media")),
    ("Home and automations", ("iot", "automation", "hardware")),
    ("System and data", ("system", "network", "security", "data")),
]


def table() -> str:
    meta = json.loads((ROOT / "scripts/registry-meta.json").read_text())
    plugins = {k: v for k, v in meta.items() if isinstance(v, dict)}
    known = {c for _, cs in GROUPS for c in cs}
    stray = sorted(k for k, v in plugins.items() if v["category"] not in known)
    if stray:
        sys.exit(f"readme-table: no group for the category of {', '.join(stray)}")
    out = [BEGIN]
    for title, categories in GROUPS:
        out += ["", f"### {title}", "", "| Plugin | What it does |", "|---|---|"]
        for slug, m in sorted(plugins.items()):
            if m["category"] in categories and m["status"] != "deprecated":
                mark = "" if m["status"] == "stable" else f" *({m['status']})*"
                out.append(f"| [`{slug}`](plugins/{slug}/){mark} | {m['description']} |")
    old = sorted(k for k, v in plugins.items() if v["status"] == "deprecated")
    if old:
        names = ", ".join(f"[`{s}`](plugins/{s}/)" for s in old)
        out += ["", f"Kept for existing installs only: {names}."]
    return "\n".join(out + ["", END])


def main() -> None:
    readme = ROOT / "README.md"
    text = readme.read_text()
    head, rest = text.split(BEGIN, 1)
    new = head + table() + rest.split(END, 1)[1]
    if "--check" in sys.argv[1:]:
        if new != text:
            sys.exit("README.md: the plugin list is stale, run scripts/readme-table.py")
        print("README.md: the plugin list is current")
        return
    readme.write_text(new)


if __name__ == "__main__":
    main()
