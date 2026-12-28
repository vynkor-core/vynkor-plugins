#!/usr/bin/env python3
"""Sign services.json, the services the plugin's page in the app offers.

    ... seed on stdin ... | sign.py <out>

Read by crates/app-core/src/choices.rs of vynkor-desktop. The hex Ed25519 seed of the
app's update key is read from stdin and written nowhere. VYNKOR_UPDATE_KEY: another
public key, for a trial.
"""

import json
import os
import re
import sys
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

UPDATE_KEY = "958811eb84e171c630325874f48ab2e18e099f1d206301eb2be60c7f2edb35f1"
PURPOSE = "vynkor-choices-v1\n"
MAX_SIZE = 64 * 1024
HERE = Path(__file__).resolve().parent


def fail(why):
    sys.exit(f"error: {why}")


def main():
    if len(sys.argv) != 2:
        fail("usage: sign.py <out>")
    services = json.loads((HERE / "services.json").read_text())
    manifest = json.loads((HERE.parent / "plugin.json").read_text())
    options = manifest["config_schema"]["x-choices"]["options"]
    if services["plugin"] != manifest["plugin_id"]:
        fail("the list is for another plugin")
    ids = [i["id"] for i in services["items"]]
    if len(set(ids)) != len(ids):
        fail("two services have the same id")
    for i in services["items"]:
        # the app leaves such an entry out without a word
        if not i["link"].startswith("https://"):
            fail(f"{i['id']}: the link must be https")
        if i["id"] not in options:
            fail(f"{i['id']}: plugin.json does not say how to work with it")

    seed = "".join(sys.stdin.read().split())
    if not re.fullmatch(r"[0-9a-fA-F]{64}", seed):
        fail("no signing seed on stdin")
    key = Ed25519PrivateKey.from_private_bytes(bytes.fromhex(seed))
    raw = key.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    if raw.hex() != os.environ.get("VYNKOR_UPDATE_KEY", UPDATE_KEY):
        fail("this is not the update key, no app would accept the list")

    payload = json.dumps(services, ensure_ascii=False, sort_keys=True)
    signature = key.sign((PURPOSE + payload).encode()).hex()
    text = json.dumps({"payload": payload, "signature": signature}, ensure_ascii=False) + "\n"
    if len(text.encode()) > MAX_SIZE:
        fail("the list is larger than the app takes")
    Path(sys.argv[1]).write_text(text)


main()
