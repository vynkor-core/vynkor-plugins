"""VDP JSON 1 device SDK for MicroPython, using the shared mqtt.py transport."""

import json
import math

from mqtt import MQTTClient

MAX_DESCRIPTOR_BYTES = 4096
MAX_VALUE_BYTES = 2048
RECENT_COMMANDS = 8
MAX_REPLY_CACHE_BYTES = 512


def tls_client(ca_file, client_cert, client_key):
    """Create an authenticated client context; the MQTT host is verified as the server name."""
    import ssl

    if not all((ca_file, client_cert, client_key)):
        raise ValueError("server CA, client certificate and private key are required")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.verify_mode = ssl.CERT_REQUIRED
    if hasattr(context, "check_hostname"):
        context.check_hostname = True
    context.load_verify_locations(cafile=ca_file)
    context.load_cert_chain(client_cert, client_key)
    return context


def valid_id(value):
    return (
        isinstance(value, str)
        and 0 < len(value) <= 64
        and all(
            part and all("A" <= c <= "Z" or "a" <= c <= "z" or "0" <= c <= "9" or c in "_-" for c in part)
            for part in value.split(".")
        )
    )


def accepts(prop, value):
    kind = prop["type"]
    if kind == "integer":
        valid = type(value) is int and abs(value) <= 9007199254740991
    elif kind == "number":
        valid = type(value) in (int, float) and math.isfinite(value)
    elif kind == "string":
        valid = isinstance(value, str) and len(value.encode()) <= 1024
    elif kind == "enum":
        valid = isinstance(value, str) and value in prop.get("choices", ())
    else:
        valid = (
            kind == "boolean"
            and type(value) is bool
            or kind == "array"
            and isinstance(value, list)
            or kind == "object"
            and isinstance(value, dict)
        )
    if not valid:
        return False
    return kind not in ("integer", "number") or (
        ("minimum" not in prop or prop["minimum"] <= value)
        and ("maximum" not in prop or value <= prop["maximum"])
    )


class Device:
    """One VDP identity. Values enter and leave through caller-supplied handlers."""

    def __init__(
        self,
        descriptor,
        host,
        ca_file,
        client_cert,
        client_key,
        port=8883,
        *,
        readers=None,
        writers=None,
        commands=None,
        firmware=None,
        idle=None,
    ):
        self.readers = readers or {}
        self.writers = writers or {}
        self.handlers = commands or {}
        if any(name in self.handlers for name in ("get_property", "set_property", "toggle_property")):
            raise ValueError("standard property commands are handled by the SDK")
        self.device_id = descriptor["device_id"]
        if type(descriptor.get("v")) is not int or descriptor["v"] != 1 or not valid_id(self.device_id):
            raise ValueError("invalid VDP 1 descriptor identity")
        self.properties = {prop["name"]: prop for prop in descriptor["properties"]}
        self.streams = descriptor.get("streams", [])
        self.firmware = firmware
        advertised = [command["name"] for command in descriptor.get("commands", [])]
        expected = set(self.handlers)
        if self.properties:
            expected.add("get_property")
        if self.writers:
            expected.add("set_property")
        self.toggle_enabled = "toggle_property" in advertised
        if self.toggle_enabled:
            if not any(self.properties.get(name, {}).get("type") == "boolean" for name in self.writers):
                raise ValueError("toggle_property requires a writable boolean")
            expected.add("toggle_property")
        if (
            len(self.properties) != len(descriptor["properties"])
            or len(advertised) != len(expected)
            or set(advertised) != expected
        ):
            raise ValueError("descriptor names or commands do not match handlers")
        if set(self.readers) != set(self.properties):
            raise ValueError("each advertised property requires a reader")
        if set(self.writers) != {
            name for name in self.properties if self.properties[name]["access"] == "read_write"
        }:
            raise ValueError("writable properties and writers must match")
        self.payload = json.dumps(descriptor).encode()
        if len(self.payload) > MAX_DESCRIPTOR_BYTES:
            raise ValueError("description exceeds SDK packet budget")
        self.topic = "vynkor/" + self.device_id
        self.pending = None
        self.recent = []
        context = tls_client(ca_file, client_cert, client_key)
        self.client = MQTTClient(
            self.device_id,
            host,
            port,
            will_topic=self.topic + "/status",
            will_msg=self._status(False),
            idle=idle,
            tls_context=context,
            server_hostname=host,
        )

    def _status(self, online):
        packet = {"v": 1, "device_id": self.device_id, "online": online}
        if self.firmware:
            packet["firmware_name"] = self.firmware
        return json.dumps(packet)

    def connect(self):
        try:
            self.client.connect(tcp_timeout=5)
            self.client.subscribe(self.topic + "/command", qos=1)
            self.client.publish(self.topic + "/capabilities", self.payload, retain=True, qos=1)
            self.client.publish(self.topic + "/status", self._status(True), retain=True, qos=1)
            self._send_pending()
        except Exception:
            self.client.close()
            raise

    def close(self):
        try:
            if self.client.sock is not None:
                self.client.publish(self.topic + "/status", self._status(False), retain=True, qos=1)
                self.client.disconnect()
        finally:
            self.client.close()

    def telemetry(self, stream, data, timestamp=None):
        if stream not in self.streams or not isinstance(data, dict):
            raise ValueError("telemetry must use an advertised stream and object data")
        packet = {"v": 1, "stream": stream, "data": data}
        if timestamp is not None:
            if type(timestamp) is not int or timestamp < 0:
                raise ValueError("timestamp must be Unix seconds")
            packet["timestamp"] = timestamp
        self.client.publish(self.topic + "/telemetry", json.dumps(packet))

    def poll(self):
        self._send_pending()
        packet = self.client.receive()
        if packet is None:
            return False
        topic, payload, packet_id, retained = packet
        if not retained and topic == self.topic + "/command":
            self.pending = self._reply(payload)
            self._send_pending()
        self.client.acknowledge(packet_id)
        return True

    def _send_pending(self):
        if self.pending is not None:
            self.client.publish(self.topic + "/response", self.pending, qos=1)
            self.pending = None

    def _reply(self, payload):
        try:
            packet = json.loads(payload)
        except (ValueError, TypeError):
            return None
        if not isinstance(packet, dict):
            return None
        msg_id = packet.get("msg_id")
        if not isinstance(msg_id, str) or not msg_id.strip() or len(msg_id) > 64:
            return None
        if type(packet.get("v")) is not int or packet["v"] != 1:
            return None
        for previous, reply in self.recent:
            if previous == msg_id:
                return reply
        code, data = self._dispatch(packet.get("command"), packet.get("params"))
        reply = json.dumps({"v": 1, "msg_id": msg_id, "error_code": code, "data": data}).encode()
        cached = (
            reply
            if len(reply) <= MAX_REPLY_CACHE_BYTES
            else json.dumps(
                {"v": 1, "msg_id": msg_id, "error_code": 6, "error": "duplicate reply exceeded cache limit"}
            ).encode()
        )
        if len(self.recent) == RECENT_COMMANDS:
            self.recent.pop(0)
        self.recent.append((msg_id, cached))
        return reply

    def _dispatch(self, command, params):
        if not isinstance(command, str) or not isinstance(params, dict):
            return 4, {}
        try:
            if command == "toggle_property" and not self.toggle_enabled:
                return 2, {}
            if command in ("get_property", "set_property", "toggle_property"):
                name = params.get("name")
                if not isinstance(name, str) or name not in self.properties:
                    return 3, {}
                prop = self.properties[name]
                if command == "set_property":
                    value = params.get("value")
                    if (
                        name not in self.writers
                        or not accepts(prop, value)
                        or len(json.dumps(value).encode()) > MAX_VALUE_BYTES
                    ):
                        return 4, {}
                    self.writers[name](value)
                elif command == "toggle_property":
                    if name not in self.writers or prop["type"] != "boolean" or "value" in params:
                        return 4, {}
                    previous = self.readers[name]()
                    if type(previous) is not bool:
                        return 5, {}
                    self.writers[name](not previous)
                actual = self.readers[name]()
                if not accepts(prop, actual) or len(json.dumps(actual).encode()) > MAX_VALUE_BYTES:
                    return 5, {}
                return 0, {"name": name, "value": actual}
            if command in self.handlers:
                data = self.handlers[command](params)
                if not isinstance(data, dict) or len(json.dumps(data).encode()) > MAX_VALUE_BYTES:
                    return 5, {}
                return 0, data
        except ValueError:
            return 4, {}
        except Exception:
            return 5, {}
        return 2, {}
