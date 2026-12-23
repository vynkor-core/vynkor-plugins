#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = ["jsonschema==4.23.0", "paho-mqtt==2.1.0"]
# ///
"""Black-box conformance checks for VDP JSON 1 over MQTT 3.1.1."""

import argparse
from contextlib import contextmanager
import json
import math
import os
from pathlib import Path
from queue import Empty, Queue
import re
import subprocess
import sys
import time
import uuid

from jsonschema import Draft202012Validator, SchemaError, ValidationError
import paho.mqtt.client as mqtt


ROOT = Path(__file__).resolve().parents[1]
SPEC = ROOT / "docs/mqtt/vdp-v1"
DESCRIPTOR = Draft202012Validator(json.loads((SPEC / "descriptor.schema.json").read_text()))
PROFILES = json.loads((SPEC / "profiles.json").read_text())
MESSAGES = {
    name: Draft202012Validator(schema)
    for name, schema in json.loads((SPEC / "messages.schema.json").read_text())["$defs"].items()
}
SAFE_INT = (1 << 53) - 1
MISSING = object()


class Failure(Exception):
    pass


def require(condition, detail):
    if not condition:
        raise Failure(detail)


def passed(label):
    print(f"PASS  {label}", flush=True)


def encode(value):
    return json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()


def reject_constant(value):
    raise ValueError(f"{value} is not a JSON number")


def decode(payload):
    return json.loads(payload.decode("utf-8"), parse_constant=reject_constant)


def validate(validator, value, label):
    try:
        validator.validate(value)
    except ValidationError as error:
        field = ".".join(map(str, error.absolute_path))
        raise Failure(f"{label}{'.' + field if field else ''}: {error.message}") from error


def descriptor(payload, device_id):
    require(len(payload) <= 8192, "capabilities exceeds 8 KiB")
    data = decode(payload)
    validate(DESCRIPTOR, data, "capabilities")
    require(
        type(data["v"]) is int and data["device_id"] == device_id,
        "capabilities identity/version mismatch",
    )
    properties = {prop["name"]: prop for prop in data["properties"]}
    commands = {command["name"]: command for command in data.get("commands", [])}
    streams = data.get("streams", [])
    require(len(properties) == len(data["properties"]), "duplicate property names")
    require(len(commands) == len(data.get("commands", [])), "duplicate command names")
    for name, prop in properties.items():
        require(
            prop.get("minimum", -math.inf) <= prop.get("maximum", math.inf),
            f"{name}: inverted range",
        )
        binding = prop.get("telemetry")
        if binding:
            require(binding["stream"] in streams, f"{name}: telemetry stream is undeclared")
            require(
                len(binding["path"].encode()) <= 192,
                f"{name}: telemetry path exceeds 192 bytes",
            )
        require(
            all(len(choice.encode()) <= 64 for choice in prop.get("choices", [])),
            f"{name}: enum choice exceeds 64 bytes",
        )
        require(len(prop.get("unit", "").encode()) <= 32, f"{name}: unit exceeds 32 bytes")
    for name, command in commands.items():
        require(
            len(command.get("description", "").encode()) <= 256,
            f"{name}: description exceeds 256 bytes",
        )
        if "input_schema" in command:
            try:
                Draft202012Validator.check_schema(command["input_schema"])
            except SchemaError as error:
                raise Failure(f"{name}: invalid input_schema: {error.message}") from error
    require(
        not any(prop["access"] == "read_write" for prop in properties.values()) or "set_property" in commands,
        "writable properties require an advertised set_property command",
    )
    validate_profiles(data.get("profiles", []), properties, commands)
    return data, properties, commands


def validate_profiles(bindings, properties, commands):
    seen = set()
    for profile in bindings:
        identity, prefix = profile["id"], profile["prefix"]
        require((identity, prefix) not in seen, f"{identity} at {prefix}: duplicate profile")
        seen.add((identity, prefix))
        definition = PROFILES.get(identity)
        if definition is None:
            continue
        writable = False
        for slot, rule in definition["properties"].items():
            name = f"{prefix}.{slot}"
            prop = properties.get(name)
            if prop is None and rule.get("optional"):
                continue
            require(prop is not None, f"{identity} at {prefix}: missing {name}")
            for field in ("type", "access", "semantic", "unit"):
                require(prop.get(field) == rule.get(field), f"{identity} at {prefix}: invalid {name}.{field}")
            for field in ("minimum", "maximum"):
                if field in rule:
                    require(prop.get(field) == rule[field], f"{identity} at {prefix}: invalid {name}.{field}")
            require(
                set(prop.get("choices", [])) == set(rule.get("choices", [])),
                f"{identity} at {prefix}: invalid {name}.choices",
            )
            require(
                not rule.get("telemetry_required") or "telemetry" in prop,
                f"{identity} at {prefix}: missing telemetry binding for {name}",
            )
            writable |= prop["access"] == "read_write"
        for slot in definition.get("commands", []):
            name = f"{prefix}.{slot}"
            require(name in commands, f"{identity} at {prefix}: missing command {name}")
            require(
                commands[name].get("input_schema") in (None, {"type": "object", "maxProperties": 0}),
                f"{identity} at {prefix}: {name} must take no parameters",
            )
        require(
            "get_property" in commands and (not writable or "set_property" in commands),
            f"{identity} at {prefix}: missing standard property commands",
        )


def accepts(prop, value):
    kind = prop["type"]
    if kind == "integer":
        valid = type(value) is int and -SAFE_INT <= value <= SAFE_INT
    elif kind == "number":
        valid = type(value) is int or type(value) is float and math.isfinite(value)
    elif kind == "enum":
        return isinstance(value, str) and value in prop["choices"]
    else:
        valid = isinstance(value, {"boolean": bool, "string": str, "object": dict, "array": list}[kind])
    if not valid:
        return False
    if kind in {"integer", "number"}:
        return prop.get("minimum", -math.inf) <= value <= prop.get("maximum", math.inf)
    return kind != "string" or len(value.encode()) <= 1024


def pointer(data, path):
    for token in path[1:].split("/"):
        key = token.replace("~1", "/").replace("~0", "~")
        if isinstance(data, dict):
            data = data.get(key, MISSING)
        elif isinstance(data, list) and re.fullmatch(r"0|[1-9][0-9]*", key):
            index = int(key)
            data = data[index] if index < len(data) else MISSING
        else:
            return MISSING
    return data


class Broker:
    def __init__(self, args, filters, callback=None):
        self.args = args
        self.messages = Queue()
        self.subscribed = Queue()
        self.failed = Queue()
        self.client = mqtt.Client(mqtt.CallbackAPIVersion.VERSION2, protocol=mqtt.MQTTv311)
        if args.username:
            self.client.username_pw_set(args.username, os.environ.get("VDP_TEST_PASSWORD"))
        if args.tls or args.ca_file or args.client_cert:
            self.client.tls_set(ca_certs=args.ca_file, certfile=args.client_cert, keyfile=args.client_key)
        self.client.connect_timeout = args.timeout

        def connected(client, _userdata, _flags, reason, _properties):
            if reason.is_failure:
                self.subscribed.put(f"MQTT connection refused: {reason}")
            else:
                result, _ = client.subscribe(filters)
                if result != mqtt.MQTT_ERR_SUCCESS:
                    self.subscribed.put(f"MQTT subscribe failed: {result}")

        def subscribed(_client, _userdata, _mid, reasons, _properties):
            self.subscribed.put(
                None
                if all(not reason.is_failure for reason in reasons)
                else f"MQTT subscribe refused: {reasons}"
            )

        def received(_client, _userdata, packet):
            if callback is None:
                self.messages.put(packet)
            else:
                try:
                    callback(self, packet)
                except (Failure, ValueError, OSError) as error:
                    self.failed.put(error)

        self.client.on_connect = connected
        self.client.on_subscribe = subscribed
        self.client.on_message = received

    def __enter__(self):
        self.client.connect(self.args.host, self.args.port, keepalive=15)
        self.client.loop_start()
        try:
            result = self.subscribed.get(timeout=self.args.timeout)
            require(result is None, result)
        except (Empty, Failure) as error:
            self.__exit__()
            raise Failure(str(error) or "timed out waiting for MQTT subscription") from error
        return self

    def __exit__(self, *_exception):
        self.client.disconnect()
        self.client.loop_stop()

    def healthy(self):
        if not self.failed.empty():
            raise self.failed.get_nowait()

    def publish(self, topic, data, *, retain=False, wait=True):
        info = self.client.publish(topic, b"" if data is None else encode(data), qos=1, retain=retain)
        require(info.rc == mqtt.MQTT_ERR_SUCCESS, f"publish to {topic} failed: {info.rc}")
        if wait:
            info.wait_for_publish(timeout=self.args.timeout)
            require(info.is_published(), f"no PUBACK for {topic}")

    def next(self, predicate, detail, timeout=None):
        deadline = time.monotonic() + (self.args.timeout if timeout is None else timeout)
        while (remaining := deadline - time.monotonic()) > 0:
            try:
                packet = self.messages.get(timeout=remaining)
            except Empty:
                break
            if predicate(packet):
                return packet
        raise Failure(f"timed out waiting for {detail}")


def command(name, params):
    return {"v": 1, "msg_id": uuid.uuid4().hex, "command": name, "params": params}


def response(link, topic, request):
    link.publish(topic + "/command", request)

    def matches(packet):
        if packet.topic != topic + "/response":
            return False
        reply = decode(packet.payload)
        return isinstance(reply, dict) and reply.get("msg_id") == request["msg_id"]

    packet = link.next(matches, f"{request['command']} response ({request['msg_id']})")
    require(not packet.retain and packet.qos == 1, "response must use QoS 1 without retain")
    reply = decode(packet.payload)
    validate(MESSAGES["response"], reply, "response")
    require(
        type(reply["v"]) is int and type(reply["error_code"]) is int,
        "invalid response version or result code",
    )
    return reply


def property_value(reply, prop):
    name = prop["name"]
    require(
        reply["error_code"] == 0,
        f"{name}: device refused: {reply.get('error', reply['error_code'])}",
    )
    data = reply.get("data", {})
    value = data.get("value", MISSING)
    require(
        data.get("name") == name and accepts(prop, value),
        f"{name}: response does not match the property descriptor",
    )
    require(len(encode(value)) <= 2048, f"{name}: reply value exceeds 2 KiB")
    return value


def retained_device(link, topic, device_id):
    packets = {}
    deadline = time.monotonic() + link.args.timeout
    while len(packets) < 2:
        packet = link.next(
            lambda message: message.retain and message.topic in {topic + "/capabilities", topic + "/status"},
            "retained capabilities and status",
            deadline - time.monotonic(),
        )
        packets[packet.topic.rsplit("/", 1)[1]] = packet
    require(packets["capabilities"].qos == 1, "retained capabilities must use QoS 1")
    status = decode(packets["status"].payload)
    validate(MESSAGES["status"], status, "status")
    require(
        type(status["v"]) is int and status.get("device_id", device_id) == device_id,
        "status identity/version mismatch",
    )
    require(status["online"], "the device is offline")
    return descriptor(packets["capabilities"].payload, device_id)


def telemetry(link, topic, data, properties, names):
    bindings = {}
    for name in names:
        prop = properties.get(name)
        require(prop and "telemetry" in prop, f"{name}: no advertised telemetry binding")
        bindings[name] = prop
    deadline = time.monotonic() + link.args.timeout
    while bindings:
        packet = link.next(
            lambda message: message.topic == topic + "/telemetry",
            "telemetry for " + ", ".join(bindings),
            deadline - time.monotonic(),
        )
        require(not packet.retain, "retained telemetry is invalid")
        sample = decode(packet.payload)
        validate(MESSAGES["telemetry"], sample, "telemetry")
        require(
            type(sample["v"]) is int and sample["stream"] in data.get("streams", []),
            "invalid telemetry version or unadvertised stream",
        )
        for name, prop in list(bindings.items()):
            binding = prop["telemetry"]
            if sample["stream"] != binding["stream"]:
                continue
            value = pointer(sample["data"], binding["path"])
            if value is not MISSING:
                require(
                    accepts(prop, value),
                    f"{name}: telemetry value has the wrong type or range",
                )
                del bindings[name]


def write_checks(link, topic, prop, replacement):
    name = prop["name"]
    require(prop["access"] == "read_write", f"{name}: property is not writable")
    require(
        accepts(prop, replacement) and len(encode(replacement)) <= 2048,
        f"{name}: test value violates its descriptor",
    )

    def read():
        return property_value(response(link, topic, command("get_property", {"name": name})), prop)

    def put(value):
        return command("set_property", {"name": name, "value": value})

    original = read()
    require(
        original != replacement,
        f"{name}: choose a value different from the current value",
    )
    invalid_values = [0 if prop["type"] == "boolean" else True]
    if prop["type"] in {"integer", "number"}:
        if "maximum" in prop and prop["maximum"] < SAFE_INT:
            invalid_values.append(math.floor(prop["maximum"]) + 1)
        elif "minimum" in prop and prop["minimum"] > -SAFE_INT:
            invalid_values.append(math.ceil(prop["minimum"]) - 1)
    elif prop["type"] == "enum":
        invalid_values.append(
            next(f"vdp-invalid-{i}" for i in range(17) if f"vdp-invalid-{i}" not in prop["choices"])
        )
    try:
        for value in invalid_values:
            rejected = response(link, topic, put(value))
            require(
                rejected["error_code"] != 0 and read() == original,
                f"{name}: invalid write was accepted or changed state",
            )
        write = put(replacement)
        link.publish(topic + "/command", {**write, "v": 2, "msg_id": uuid.uuid4().hex})
        require(
            read() == original,
            f"{name}: command from a different protocol version changed state",
        )
        first = response(link, topic, write)
        actual = property_value(first, prop)
        require(
            prop["type"] in {"integer", "number"} or actual == replacement,
            f"{name}: returned an unexpected value",
        )
        require(
            actual != original and read() == actual,
            f"{name}: write did not produce an observable change; choose a different test value",
        )
        require(
            property_value(response(link, topic, put(original)), prop) == original,
            f"{name}: restore failed",
        )
        replay = response(link, topic, write)
        require(
            replay == first and read() == original,
            f"{name}: a duplicate was executed again or returned a different result",
        )
    finally:
        require(
            property_value(response(link, topic, put(original)), prop) == original and read() == original,
            f"{name}: could not restore original value; inspect the test device",
        )


def toggle_checks(link, topic, prop):
    name = prop["name"]
    require(
        prop["type"] == "boolean" and prop["access"] == "read_write", f"{name}: writable boolean required"
    )

    def run(operation, **params):
        return response(link, topic, command(operation, {"name": name, **params}))

    initial = property_value(run("get_property"), prop)
    toggle = command("toggle_property", {"name": name})
    try:
        first = response(link, topic, toggle)
        require(property_value(first, prop) is (not initial), f"{name}: toggle did not invert the state")
        require(
            property_value(run("set_property", value=initial), prop) is initial, f"{name}: restore failed"
        )
        replay = response(link, topic, toggle)
        require(
            replay == first and property_value(run("get_property"), prop) is initial,
            f"{name}: replay inverted the state again or returned a different result",
        )
    finally:
        require(
            property_value(run("set_property", value=initial), prop) is initial,
            f"{name}: could not restore the original value",
        )


def firmware(args):
    topic = f"vynkor/{args.device_id}"
    filters = [(topic + "/" + suffix, 1) for suffix in ("capabilities", "status", "response", "telemetry")]
    with Broker(args, filters) as link:
        data, properties, commands = retained_device(link, topic, args.device_id)
        passed("retained descriptor and online status")
        known = [
            entry["id"] + "@" + entry["prefix"]
            for entry in data.get("profiles", [])
            if entry["id"] in PROFILES
        ]
        if known:
            passed("declared common profiles: " + ", ".join(known))
        for entry in data.get("profiles", []):
            if entry["id"] not in PROFILES:
                print(f"SKIP  unknown profile {entry['id']} at {entry['prefix']}")
        required = {
            (entry["id"], entry["prefix"]) for entry in data.get("profiles", []) if entry["id"] in PROFILES
        }
        for entry in args.require_profile:
            identity, separator, prefix = entry.partition("@")
            require(separator and (identity, prefix) in required, f"required common profile missing: {entry}")
        if args.read or args.write_property or args.read_only_property:
            require("get_property" in commands, "get_property is not advertised")
        if "get_property" in commands:
            name = next(f"vdp.missing.{i}" for i in range(65) if f"vdp.missing.{i}" not in properties)
            require(
                response(link, topic, command("get_property", {"name": name}))["error_code"] != 0,
                "unknown property must be rejected",
            )
            passed("unknown property rejected with a correlated QoS 1 reply")
        for name in list(dict.fromkeys(args.read)):
            require(name in properties, f"{name}: property is not advertised")
            property_value(
                response(link, topic, command("get_property", {"name": name})),
                properties[name],
            )
            passed(f"typed read {name}")
        for name in args.read_only_property:
            prop = properties.get(name)
            require(
                prop and prop["access"] == "read",
                f"{name}: not an advertised read-only property",
            )
            current = property_value(response(link, topic, command("get_property", {"name": name})), prop)
            reply = response(link, topic, command("set_property", {"name": name, "value": current}))
            require(
                reply["error_code"] != 0,
                f"{name}: write to a read-only property was accepted",
            )
            passed(f"read-only write rejected for {name}")
        if args.write_property:
            require(
                args.write_property in properties,
                f"{args.write_property}: property is not advertised",
            )
            require("set_property" in commands, "set_property is not advertised")
            write_checks(
                link,
                topic,
                properties[args.write_property],
                decode(args.write_value.encode()),
            )
            passed(f"write, rejection, deduplication and restore for {args.write_property}")
        if args.toggle_property:
            require(args.toggle_property in properties, f"{args.toggle_property}: property is not advertised")
            require("toggle_property" in commands, "toggle_property is not advertised")
            toggle_checks(link, topic, properties[args.toggle_property])
            passed(f"atomic toggle and duplicate recovery for {args.toggle_property}")
        if args.telemetry_property:
            telemetry(link, topic, data, properties, args.telemetry_property)
            passed("typed telemetry on the advertised bindings")
        if args.observe_reconnect:
            print(
                "Power off the isolated test device, then reconnect it after OFFLINE is printed.",
                flush=True,
            )

            def status_matches(packet, value):
                if packet.topic != topic + "/status" or packet.retain:
                    return False
                status = decode(packet.payload)
                validate(MESSAGES["status"], status, "reconnect status")
                require(
                    type(status["v"]) is int and status.get("device_id", args.device_id) == args.device_id,
                    "reconnect status identity/version mismatch",
                )
                return status["online"] is value

            link.next(
                lambda packet: status_matches(packet, False),
                "device offline",
                args.observe_reconnect,
            )
            print("OFFLINE — reconnect the device now.", flush=True)
            deadline = time.monotonic() + args.observe_reconnect
            packet = link.next(
                lambda packet: packet.topic == topic + "/capabilities" or status_matches(packet, True),
                "device to republish capabilities",
                deadline - time.monotonic(),
            )
            require(
                packet.topic == topic + "/capabilities" and packet.qos == 1,
                "device must republish capabilities before reporting online",
            )
            descriptor(packet.payload, args.device_id)
            link.next(
                lambda packet: status_matches(packet, True),
                "device back online",
                deadline - time.monotonic(),
            )
    if args.observe_reconnect:
        with Broker(args, filters) as new_observer:
            retained_device(new_observer, topic, args.device_id)
        passed("offline, reconnect and retained rediscovery")
    skipped = [
        name
        for name, enabled in (
            ("typed reads", args.read),
            ("writes", args.write_property),
            ("telemetry", args.telemetry_property),
            ("reconnect", args.observe_reconnect),
        )
        if not enabled
    ]
    if skipped:
        print("SKIP  " + ", ".join(skipped))


@contextmanager
def test_kernel(args, name):
    runner = ROOT / "scripts/test-kernel.sh"
    env = {**os.environ, "VYN_CALL_PERMISSIONS": "network"}
    try:
        subprocess.run(
            [
                runner,
                "up",
                name,
                "mqtt",
                "-e",
                f"mqtt:MQTT_PLUGIN_BROKER_HOST={args.host}",
                "-e",
                f"mqtt:MQTT_PLUGIN_BROKER_PORT={args.port}",
            ],
            env=env,
            check=True,
            timeout=180,
        )
        yield lambda action, params: subprocess.run(
            [
                runner,
                "act",
                name,
                action,
                encode(params).decode(),
                str(int(args.timeout * 1000)),
            ],
            env=env,
            capture_output=True,
            text=True,
            timeout=args.timeout + 5,
        )
    finally:
        subprocess.run([runner, "down", name], env=env, check=False, timeout=15)


def controller(args):
    token = uuid.uuid4().hex[:12]
    device_id = "conformance-" + token
    device = {"device_id": device_id}
    topic = f"vynkor/{device_id}"
    fixture = json.loads((SPEC / "examples/room-controller.json").read_text())
    fixture["device_id"] = device_id
    _, properties, _ = descriptor(encode(fixture), device_id)
    state = {"air.temperature": 23.5, "fan.power": False, "fan.speed": 0, "fan.mode": "manual"}
    received = Queue()

    def respond(link, packet):
        request = decode(packet.payload)
        validate(MESSAGES["command"], request, "controller command")
        require(
            not packet.retain and packet.qos == 1,
            "controller command must use QoS 1 without retain",
        )
        operation, params = request["command"], request["params"]
        name = params.get("name")
        received.put((operation, name))
        if operation == "get_property" and name == "air.humidity":
            return  # Force a timeout without taking the whole device offline.
        error_code = 0
        if operation == "shade.stop" and not params:
            pass
        elif operation == "toggle_property" and name == "fan.power":
            state[name] = not state[name]
        elif name not in state or operation not in {"get_property", "set_property"}:
            error_code = 2
        elif operation == "set_property":
            if properties[name]["access"] != "read_write" or not accepts(
                properties[name], params.get("value")
            ):
                error_code = 4
            else:
                state[name] = params["value"]
        data = {"name": name, "value": state[name]} if not error_code and name in state else {}
        reply = {
            "v": 1,
            "msg_id": request["msg_id"],
            "error_code": error_code,
            "data": data,
        }
        if operation == "get_property" and name == "air.temperature":
            stale = {
                **reply,
                "msg_id": uuid.uuid4().hex,
                "data": {"name": name, "value": 99},
            }
            link.publish(topic + "/response", stale, wait=False)
        link.publish(topic + "/response", reply, wait=False)

    with Broker(args, [(topic + "/command", 1)], respond) as link:
        try:
            link.publish(topic + "/capabilities", fixture, retain=True)
            link.publish(topic + "/status", {"v": 1, "online": True}, retain=True)
            with test_kernel(args, "vdp-" + token) as call:

                def request(action, params, error=None):
                    result = call(action, params)
                    link.healthy()
                    if error is not None:
                        require(
                            result.returncode != 0 and error in result.stderr,
                            f"{action}: expected {error!r}, got {result.stderr or result.stdout}",
                        )
                        return None
                    require(result.returncode == 0, f"{action}: {result.stderr}")
                    return decode(result.stdout.encode())

                def eventually(check, detail):
                    deadline = time.monotonic() + args.timeout
                    while time.monotonic() < deadline:
                        if check():
                            return
                        time.sleep(0.1)
                    raise Failure(f"timed out waiting for {detail}")

                def discovered():
                    return any(
                        entry["device_id"] == device_id and entry["has_descriptor"] and entry["online"]
                        for entry in request("mqtt_device_list", {})["devices"]
                    )

                def capabilities():
                    return request("mqtt_device_info", device)["capabilities"]

                eventually(discovered, "retained discovery by a late controller")
                require(
                    capabilities() == fixture,
                    "controller descriptor differs from the advertised catalog",
                )
                fans = request("mqtt_device_list", {"profile": "vdp.fan.1"})["devices"]
                match = next((entry for entry in fans if entry["device_id"] == device_id), None)
                require(
                    match and {"id": "vdp.fan.1", "prefix": "fan"} in match["profiles"],
                    "profile filter omitted the fan binding",
                )
                wrong = request("mqtt_device_list", {"profile": "vdp.unknown.1"})["devices"]
                require(
                    all(entry["device_id"] != device_id for entry in wrong),
                    "profile filter returned a device without that profile",
                )
                passed("controller discovers the retained descriptor and filters by profile")

                read = request("mqtt_property_get", {**device, "name": "air.temperature"})
                require(
                    read["data"]["value"] == 23.5,
                    "controller accepted a reply with a mismatched ID",
                )
                for name, value in (("fan.speed", 2), ("fan.mode", "auto")):
                    reply = request("mqtt_property_set", {**device, "name": name, "value": value})
                    require(
                        reply["data"]["value"] == value,
                        f"controller did not write {name}",
                    )
                for name, value, error in (
                    ("air.temperature", 20, "read-only"),
                    ("fan.speed", 101, "advertised property"),
                    ("fan.mode", True, "advertised property"),
                ):
                    request(
                        "mqtt_property_set",
                        {**device, "name": name, "value": value},
                        error,
                    )
                bad_cover = {**device, "command": "shade.stop", "params": {"position": 50}}
                request("mqtt_device_command_confirmed", bad_cover, "takes no parameters")
                stopped = request("mqtt_device_command_confirmed", {**bad_cover, "params": {}})
                require(stopped["success"], "cover profile stop was not dispatched")
                toggle = {**device, "command": "toggle_property", "params": {"name": "fan.power"}}
                request(
                    "mqtt_device_command_confirmed",
                    {**toggle, "params": {"name": "fan.speed"}},
                    "writable boolean",
                )
                request(
                    "mqtt_device_command_confirmed",
                    {**toggle, "params": {"name": "fan.power", "value": True}},
                    "no value",
                )
                toggled = request("mqtt_device_command_confirmed", toggle)
                require(toggled["data"]["value"] is True, "controller did not relay the atomic toggle")
                observed = [received.get_nowait() for _ in range(received.qsize())]
                require(
                    observed
                    == [
                        ("get_property", "air.temperature"),
                        ("set_property", "fan.speed"),
                        ("set_property", "fan.mode"),
                        ("shade.stop", None),
                        ("toggle_property", "fan.power"),
                    ],
                    f"unexpected commands on the broker: {observed}",
                )
                passed("correlated read, typed writes and local rejection before publishing invalid writes")

                timeout = request(
                    "mqtt_device_command",
                    {
                        **device,
                        "command": "get_property",
                        "params": {"name": "air.humidity"},
                        "timeout_ms": 500,
                    },
                )
                require(
                    timeout["success"] is False and "timeout" in timeout["error"],
                    "controller did not surface the device timeout",
                )
                passed("device timeout surfaces as a failed command")

                link.publish(
                    topic + "/telemetry",
                    {"v": 1, "stream": "air", "data": {"temperature": 23.5}},
                )

                def sample_found():
                    history = request(
                        "mqtt_device_telemetry",
                        {**device, "property": "air.temperature", "limit": 1},
                    )
                    return bool(history["telemetry"] and history["telemetry"][-1]["value"] == 23.5)

                eventually(sample_found, "typed telemetry history")
                passed("controller stores telemetry and resolves its JSON Pointer")

                def cache_equals(payload):
                    cached = request("mqtt_last_message", {"topic": topic + "/capabilities"})
                    return cached["found"] and json.loads(cached["payload"]) == payload

                wrong_units = {
                    **fixture,
                    "properties": [
                        dict(prop, unit="K") if prop["name"] == "air.temperature" else prop
                        for prop in fixture["properties"]
                    ],
                }
                for bad in (
                    {**fixture, "v": 2},
                    {**fixture, "properties": [{"name": "bad"}]},
                    wrong_units,
                ):
                    link.publish(topic + "/capabilities", bad, retain=True)
                    eventually(lambda: cache_equals(bad), "invalid descriptor delivery")
                    require(
                        capabilities() == fixture,
                        "invalid descriptor replaced the valid catalog",
                    )
                link.publish(topic + "/capabilities", None, retain=True)
                eventually(lambda: capabilities() is None, "capabilities tombstone")
                passed("unsupported and malformed descriptors ignored; tombstone removes the catalog")
        finally:
            try:
                link.publish(topic + "/capabilities", None, retain=True)
            finally:
                link.publish(topic + "/status", None, retain=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=1883)
    parser.add_argument("--timeout", type=float, default=10, help="MQTT timeout in seconds")
    parser.add_argument("--username", help="MQTT username; password from VDP_TEST_PASSWORD")
    parser.add_argument("--tls", action="store_true", help="use platform trust store")
    parser.add_argument("--ca-file", help="trusted PEM CA for MQTT TLS")
    parser.add_argument("--client-cert", help="client certificate for mutual TLS")
    parser.add_argument("--client-key", help="private key for the mutual TLS certificate")
    mode = parser.add_subparsers(dest="mode", required=True)
    check = mode.add_parser("firmware", help="verify a board or a firmware emulator")
    check.add_argument("device_id")
    check.add_argument("--require-profile", action="append", default=[], metavar="ID@PREFIX")
    check.add_argument("--read", action="append", default=[], metavar="PROPERTY")
    check.add_argument("--telemetry-property", action="append", default=[], metavar="PROPERTY")
    check.add_argument(
        "--read-only-property",
        action="append",
        default=[],
        metavar="PROPERTY",
        help="verify write rejection by sending the current value",
    )
    check.add_argument(
        "--write-property",
        metavar="PROPERTY",
        help="isolated test property; changes its value temporarily",
    )
    check.add_argument("--write-value", metavar="JSON")
    check.add_argument(
        "--toggle-property", metavar="PROPERTY", help="isolated writable boolean for the atomic toggle test"
    )
    check.add_argument(
        "--observe-reconnect",
        type=float,
        metavar="SECONDS",
        help="wait for an operator-initiated disconnect/reconnect",
    )
    mode.add_parser("controller", help="verify the Vynkor MQTT plugin in a throwaway test kernel")
    args = parser.parse_args()
    if bool(args.client_cert) != bool(args.client_key):
        parser.error("--client-cert and --client-key must be used together")
    if not math.isfinite(args.timeout) or args.timeout <= 0 or not 1 <= args.port <= 65535:
        parser.error("valid port and a finite positive timeout are required")
    if args.mode == "controller":
        if (
            args.username
            or args.tls
            or args.ca_file
            or args.client_cert
            or not re.fullmatch(r"[A-Za-z0-9.-]+", args.host)
        ):
            parser.error(
                "controller tests require an isolated plain MQTT broker specified by hostname or IPv4"
            )
    elif bool(args.write_property) != (args.write_value is not None):
        parser.error("--write-property and --write-value must be used together")
    if (
        args.mode == "firmware"
        and args.observe_reconnect is not None
        and (not math.isfinite(args.observe_reconnect) or args.observe_reconnect <= 0)
    ):
        parser.error("timeouts must be positive")
    if args.mode == "firmware" and (
        not re.fullmatch(r"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*", args.device_id) or len(args.device_id) > 64
    ):
        parser.error("invalid VDP device ID")
    try:
        (firmware if args.mode == "firmware" else controller)(args)
    except (
        Failure,
        OSError,
        ValueError,
        RuntimeError,
        subprocess.SubprocessError,
    ) as error:
        print(f"FAIL  {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
