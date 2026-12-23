#!/usr/bin/env python3
"""Prepare client CSRs and a dedicated, mutually authenticated Mosquitto listener."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def identity(device, generation):
    if type(generation) is not int or not 1 <= generation <= 999999:
        raise ValueError("generation must be an integer from 1 to 999999")
    if device is None:
        return f"vdp-controller.{generation}"
    if not re.fullmatch(r"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*", device):
        raise ValueError(f"invalid VDP device ID: {device!r}")
    name = f"vdp-device.{device}.{generation}"
    if len(name) > 64:
        raise ValueError(f"device ID too long for its certificate identity: {device!r}")
    return name


def csr(args):
    principal = identity(args.device_id, args.generation)
    target = Path(args.output) / principal
    target.mkdir(mode=0o700, parents=True, exist_ok=False)
    key = target / "client.key.pem"
    request = target / "client.csr.pem"
    subprocess.run(
        [
            "openssl",
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-noenc",
            "-subj",
            f"/CN={principal}",
            "-keyout",
            key,
            "-out",
            request,
        ],
        check=True,
        umask=0o077,
    )
    print(request)


def file_value(path):
    value = str(Path(path).resolve())
    if any(c.isspace() or ord(c) < 32 or c in "#\"'" for c in value):
        raise ValueError(f"unsupported path for Mosquitto: {value!r}")
    if not Path(value).is_file():
        raise ValueError(f"missing file: {value}")
    return value


def atomic_write(path, content):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False, mode="w", encoding="utf-8") as output:
        staged = Path(output.name)
        try:
            output.write(content)
            output.flush()
            os.fchmod(
                output.fileno(), 0o644
            )  # These files hold public config and identities, no private keys.
            os.fsync(output.fileno())
            os.replace(staged, path)
        finally:
            staged.unlink(missing_ok=True)


def render(args):
    inventory = json.loads(Path(args.inventory).read_text(encoding="utf-8"))
    if not isinstance(inventory, dict) or not isinstance(inventory.get("devices"), dict):
        raise ValueError("inventory requires controller generation and a devices object")
    controller = identity(None, inventory.get("controller"))
    devices = [
        (device, identity(device, generation)) for device, generation in sorted(inventory["devices"].items())
    ]
    server_cert, server_key, client_ca = map(file_value, (args.server_cert, args.server_key, args.client_ca))
    crl = file_value(args.crl) if args.crl else None
    bind = args.bind
    if not re.fullmatch(r"[A-Za-z0-9:.\-]+", bind) or not 1 <= args.port <= 65535:
        raise ValueError("invalid bind address or port")
    target = Path(args.output).resolve()
    acl = target / "vdp.acl"
    if any(c.isspace() or ord(c) < 32 or c in "#\"'" for c in str(acl)):
        raise ValueError("invalid output path for Mosquitto")
    sections = [
        f"user {controller}",
        *[f"topic read vynkor/+/{suffix}" for suffix in ("capabilities", "status", "response", "telemetry")],
        "topic write vynkor/+/command",
    ]
    for device, principal in devices:
        prefix = f"vynkor/{device}"
        sections.extend(
            [
                "",
                f"user {principal}",
                f"topic read {prefix}/command",
                *[
                    f"topic write {prefix}/{suffix}"
                    for suffix in ("capabilities", "status", "response", "telemetry")
                ],
            ]
        )
    config = [
        f"listener {args.port} {bind}",
        "allow_anonymous false",
        "tls_version tlsv1.2",
        f"cafile {client_ca}",
        f"certfile {server_cert}",
        f"keyfile {server_key}",
        "require_certificate true",
        "use_identity_as_username true",
        "use_username_as_clientid true",
        f"acl_file {acl}",
    ]
    if crl:
        config.append(f"crlfile {crl}")
    target.mkdir(parents=True, exist_ok=True)
    atomic_write(acl, "\n".join(sections) + "\n")
    atomic_write(target / "mosquitto.conf", "\n".join(config) + "\n")
    print(target / "mosquitto.conf")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    credentials = actions.add_parser(
        "csr", help="create a new private key and CSR; sign with a client-only CA"
    )
    credentials.add_argument("--device-id", help="omit for the controller identity")
    credentials.add_argument("--generation", type=int, required=True)
    credentials.add_argument("--output", required=True)
    listener = actions.add_parser(
        "render", help="generate broker configuration and ACL from approved identities"
    )
    listener.add_argument("--inventory", required=True)
    listener.add_argument("--output", required=True)
    listener.add_argument("--server-cert", required=True)
    listener.add_argument("--server-key", required=True)
    listener.add_argument("--client-ca", required=True)
    listener.add_argument("--crl")
    listener.add_argument("--bind", default="127.0.0.1")
    listener.add_argument("--port", type=int, default=8883)
    args = parser.parse_args()
    try:
        (csr if args.action == "csr" else render)(args)
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(f"VDP provisioning: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
