"""Copy to a test ESP32 after supplying config.json and its TLS material."""

import json
import time

import machine
import network

from vdp import Device


def main():
    with open("config.json") as source:
        cfg = json.load(source)

    station = network.WLAN(network.STA_IF)
    station.active(True)
    station.connect(cfg["wifi"]["ssid"], cfg["wifi"]["password"])
    started = time.ticks_ms()
    while not station.isconnected():
        if time.ticks_diff(time.ticks_ms(), started) > 15000:
            raise OSError("Wi-Fi connection timeout")
        time.sleep_ms(200)

    # The clock must already be synchronized from a trusted source for TLS.
    if time.gmtime()[0] < 2025:
        raise OSError("Set the board RTC before using TLS")
    output = machine.Pin(cfg["gpio"], machine.Pin.OUT, value=0)
    name = "indicator.power"
    device = Device(
        {
            "v": 1,
            "device_id": cfg["device_id"],
            "profiles": [{"id": "vdp.switch.1", "prefix": "indicator"}],
            "properties": [
                {
                    "name": name,
                    "type": "boolean",
                    "access": "read_write",
                    "semantic": "power",
                    "telemetry": {"stream": "indicator", "path": "/power"},
                }
            ],
            "commands": [{"name": "get_property"}, {"name": "set_property"}, {"name": "toggle_property"}],
            "streams": ["indicator"],
        },
        cfg["host"],
        cfg["ca_file"],
        cfg["client_cert"],
        cfg["client_key"],
        port=cfg.get("port", 8883),
        readers={name: lambda: bool(output.value())},
        writers={name: lambda on: output.value(int(on))},
        firmware="vdp-esp32-switch",
    )
    while True:
        try:
            device.connect()
            last = time.ticks_ms()
            while True:
                device.poll()
                now = time.ticks_ms()
                if time.ticks_diff(now, last) >= 5000:
                    device.telemetry("indicator", {"power": bool(output.value())})
                    last = now
        except OSError:
            device.client.close()
            time.sleep(2)
        except KeyboardInterrupt:
            device.close()
            break


main()
