#!/usr/bin/env python3
"""Shared actions must be covered by an interface (FOUNDATION FND-01).

The kernel refuses calls to an action that several running plugins declare
unless the operator picks one with `providers: {<interface>: <plugin>}`.
That only works when the action belongs to an interface and every
declaring plugin says so. This check, over all plugins here:

1. every `implements` entry names an interface in scripts/interfaces/
   (a copy of vynkor-wire's interfaces/*.json) and the plugin declares all
   of its actions — the kernel refuses the manifest otherwise;
2. every action declared by two or more plugins is in an interface that
   each of those plugins implements.

Exits 1 with one line per problem.
"""

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent


def load_catalog():
    cat = {}
    for f in sorted((ROOT / "scripts" / "interfaces").glob("*.json")):
        i = json.loads(f.read_text(encoding="utf-8"))
        cat[f"{i['name']}@{i['version']}"] = set(i["actions"])
    return cat


def ref_key(ref):
    return ref if "@" in ref else f"{ref}@1"


def main():
    catalog = load_catalog()
    declared = {}
    implements = {}
    for pj in sorted(ROOT.glob("plugins/*/plugin.json")):
        slug = pj.parent.name
        m = json.loads(pj.read_text(encoding="utf-8"))
        declared[slug] = {
            a if isinstance(a, str) else a.get("name") for a in m.get("actions", [])
        }
        implements[slug] = [ref_key(r) for r in m.get("implements", [])]

    problems = []
    for slug, refs in implements.items():
        for ref in refs:
            if ref not in catalog:
                problems.append(f"{slug}: implements unknown interface {ref}")
                continue
            missing = sorted(catalog[ref] - declared[slug])
            if missing:
                problems.append(
                    f"{slug}: implements {ref} but does not declare {', '.join(missing)}"
                )

    owners = {}
    for slug, actions in declared.items():
        for a in actions:
            owners.setdefault(a, []).append(slug)
    for action, slugs in sorted(owners.items()):
        if len(slugs) < 2:
            continue
        for slug in slugs:
            if not any(action in catalog.get(r, ()) for r in implements[slug]):
                problems.append(
                    f"{slug}: {action} is also declared by "
                    f"{', '.join(s for s in slugs if s != slug)} but is not in an "
                    f"interface {slug} implements; add it to an interface "
                    f"(vynkor-wire interfaces/, copied to scripts/interfaces/) or rename it"
                )

    for p in problems:
        print(p)
    if problems:
        return 1
    print(f"interfaces ok: {len(catalog)} interfaces, {len(declared)} plugins")
    return 0


if __name__ == "__main__":
    sys.exit(main())
