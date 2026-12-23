"""Run the reference firmware against a real MQTT broker with emulated GPIO."""

import argparse
from pathlib import Path
import socket
import sys
import time
from types import SimpleNamespace

FIRMWARE = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(FIRMWARE), str(FIRMWARE / "stubs")]

import app  # noqa: E402
import mqtt  # noqa: E402


class MicroPythonSocket(socket.socket):
    def recv(self, count):
        try:
            return super().recv(count)
        except TimeoutError:
            raise OSError(110, "socket timeout") from None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", default=1883, type=int)
    parser.add_argument("--device-id", default="vdp-reference")
    args = parser.parse_args()

    time.ticks_ms = lambda: int(time.monotonic() * 1000)
    time.ticks_diff = lambda a, b: a - b
    time.ticks_add = lambda a, b: a + b
    mqtt.socket = SimpleNamespace(
        socket=MicroPythonSocket,
        getaddrinfo=socket.getaddrinfo,
        AF_INET=socket.AF_INET,
        SOCK_STREAM=socket.SOCK_STREAM,
    )
    app.log = lambda message: print(message, flush=True)
    board = app.Agent(
        {
            "device": {"id": args.device_id},
            "mqtt": {"host": args.host, "port": args.port, "keepalive": 5},
            "pins": {"led": {"pin": 5, "mode": "out", "default": False}},
            "sensors": {"room": {"pin": 4, "driver": "dht22"}},
            "telemetry_interval_s": 1,
        }
    )
    board.setup()
    board.mqtt_connect()
    next_telemetry = time.ticks_ms()
    try:
        while True:
            packet = board.client.receive()
            if packet:
                board.receive_command(packet)
            now = time.ticks_ms()
            board.poll_sensors(now)
            if now >= next_telemetry:
                board.publish_telemetry()
                next_telemetry = now + 1000
    except KeyboardInterrupt:
        board.publish_status(False)
    finally:
        board.client.close()


if __name__ == "__main__":
    main()
