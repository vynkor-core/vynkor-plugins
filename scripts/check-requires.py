#!/usr/bin/env python3
"""Every action a plugin calls must belong to a declared dependency.

`requires` (hard): the kernel starts the dependency first and refuses the
plugin when it is not configured. `uses` (optional): the plugin degrades
without it; nothing is enforced at load, `vyn doctor` reports it.

A call is any string literal in a plugin's non-test Rust source that names
an action another plugin declares in its plugin.json. Names the plugin
declares itself are skipped (speech and stt both declare stt_*), and so are
plugins in EXEMPT, whose calls are chosen at runtime (agent runs whatever
tools the operator grants).

A `uses` entry may name an interface instead of a plugin (`"tts@1"`, from
scripts/interfaces/): it covers every action of that interface, whichever
plugin implements it (tts or speech). `requires` names plugins only: the
kernel starts those first, so it needs an id.

Prints the line to add for every violation and exits 1. See vynkor
docs/FOUNDATION.md, FND-02.
"""

import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXEMPT = {"agent"}
LITERAL = re.compile(r'"([a-z][a-z0-9_]{2,})"')


def action_names(manifest):
    for a in manifest.get("actions", []):
        name = a if isinstance(a, str) else a.get("name")
        if name:
            yield name


def load_interfaces():
    out = {}
    for f in sorted((ROOT / "scripts" / "interfaces").glob("*.json")):
        i = json.loads(f.read_text(encoding="utf-8"))
        out[f"{i['name']}@{i['version']}"] = set(i["actions"])
    return out


def non_test_source(path):
    text = path.read_text(encoding="utf-8")
    # unit tests sit at the end of the file behind #[cfg(test)]
    return text.split("#[cfg(test)]", 1)[0]


def main():
    manifests = {}
    owners = {}
    for pj in sorted(ROOT.glob("plugins/*/plugin.json")):
        slug = pj.parent.name
        m = json.loads(pj.read_text(encoding="utf-8"))
        manifests[slug] = m
        for name in action_names(m):
            owners.setdefault(name, set()).add(slug)

    interfaces = load_interfaces()
    failures = 0
    for slug, m in manifests.items():
        if slug in EXEMPT:
            continue
        own = set(action_names(m))
        declared = set(m.get("requires", [])) | set(m.get("uses", []))
        covered = set()
        for ref in declared:
            covered |= interfaces.get(ref, set())
        calls = {}
        for src in sorted((ROOT / "plugins" / slug / "src").rglob("*.rs")):
            for name in LITERAL.findall(non_test_source(src)):
                if name in own or name in covered:
                    continue
                for owner in owners.get(name, ()):
                    if owner != slug:
                        calls.setdefault(owner, set()).add(name)
        for owner in sorted(calls):
            if owner in declared:
                continue
            failures += 1
            sample = ", ".join(sorted(calls[owner])[:3])
            print(
                f"{slug}: calls {owner} ({sample}) but neither requires nor "
                f'uses it: add "{owner}" to "requires" (hard) or "uses" '
                f"(optional) in plugins/{slug}/plugin.json"
            )
        for dep in sorted(m.get("requires", [])):
            if "@" in dep:
                failures += 1
                print(
                    f"{slug}: requires {dep}: requires names plugins only "
                    f"(the kernel starts them first); put interfaces in uses"
                )
        for dep in sorted(declared):
            if "@" in dep:
                if dep not in interfaces:
                    failures += 1
                    print(f"{slug}: uses {dep}, which is not an interface in scripts/interfaces/")
            elif dep not in manifests:
                failures += 1
                print(f"{slug}: declares dependency {dep}, which is not a plugin here")
    if failures:
        print(f"{failures} undeclared or unknown dependenc(ies)", file=sys.stderr)
        return 1
    print(f"dependencies ok: {len(manifests)} plugins")
    return 0


if __name__ == "__main__":
    sys.exit(main())
