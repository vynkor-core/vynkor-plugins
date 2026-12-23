import json
import machine
import network
import os
import sys
import time

import mqtt

VERSION = '0.4.2'
CONFIG_PATH = 'config.json'
OVERRIDE_PATH = 'overrides.json'
OVERRIDE_TMP = 'overrides.tmp'
OVERRIDE_MAX = 2048
# Overrides from 0.3.0 on hold the complete pin and sensor sets; older ones
# only add to config.json and must keep merging.
OVERRIDE_FORMAT = 2
LOG_PATH = 'log.txt'

COMMANDS = [
    'ping', 'config_get', 'config_set', 'reboot', 'get_property',
]

# GPIO wired to the SPI flash: touching one hangs or reboot-loops the chip.
FLASH_PINS = (6, 7, 8, 9, 10, 11)
# ESP32 GPIO without an output driver.
INPUT_ONLY = (34, 35, 36, 37, 38, 39) if sys.platform == 'esp32' else ()

WRITABLE = ('out', 'pwm')
DRIVERS = ('dht11', 'dht22', 'ds18b20')
DS18B20_CONVERT_MS = 750
# Without MQTT this long, reboot: a live loop that never reconnects is as
# dead as a hung one, and the hardware watchdog cannot see it.
OFFLINE_RESET_S = 600
# Every Nth failed join, restart the radio instead of only re-calling connect.
WIFI_RADIO_RESET_EVERY = 3
RECENT_COMMANDS = 8
MAX_CACHED_RESPONSE_BYTES = 512
MAX_DESCRIPTOR_BYTES = 4 * 1024


class UnknownCommand(Exception):
    code = 2


class UnknownPin(Exception):
    code = 3


class BadParams(Exception):
    code = 4


class HardwareError(Exception):
    code = 5


def valid_property_name(name):
    return (isinstance(name, str) and 0 < len(name) <= 64
            and all(part and all(
                'a' <= c <= 'z' or 'A' <= c <= 'Z' or '0' <= c <= '9' or c in '_-'
                for c in part) for part in name.split('.')))


def log(msg):
    try:
        line = '[%d] %s\n' % (time.ticks_ms() // 1000, msg)
        with open(LOG_PATH, 'a') as f:
            f.write(line)
        if os.stat(LOG_PATH)[6] > 6000:
            with open(LOG_PATH) as f:
                tail = f.read()[-3000:]
            with open(LOG_PATH, 'w') as f:
                f.write(tail)
    except Exception:
        pass


def load_overrides():
    try:
        with open(OVERRIDE_PATH) as f:
            value = json.load(f)
        if isinstance(value, dict):
            return value
    except Exception:
        pass
    return None


def save_overrides(data):
    blob = json.dumps(data)
    if len(blob) > OVERRIDE_MAX:
        raise BadParams('config blob too large (%d bytes)' % len(blob))
    with open(OVERRIDE_TMP, 'w') as f:
        f.write(blob)
    try:
        os.remove(OVERRIDE_PATH)
    except OSError:
        pass
    os.rename(OVERRIDE_TMP, OVERRIDE_PATH)


def merge(base, over):
    out = dict(base)
    for key in over:
        if isinstance(over[key], dict) and isinstance(out.get(key), dict):
            out[key] = merge(out[key], over[key])
        else:
            out[key] = over[key]
    return out


def load_config():
    with open(CONFIG_PATH) as f:
        cfg = json.load(f)
    over = load_overrides()
    if not over:
        return cfg
    out = merge(cfg, over)
    if over.get('v') == OVERRIDE_FORMAT:
        # Complete sets replace config.json's, so a removal sticks.
        for key in ('pins', 'sensors'):
            if key in over:
                out[key] = over[key]
    return out


class Debouncer:
    """Turns raw digital reads into stable changes.

    update() is called every loop pass (~20 ms) with the raw level and the
    current ticks_ms(). It returns the new stable level when the input has
    changed and settled, or None otherwise.
    """

    def __init__(self, level, settle_ms):
        self.stable = level
        self.settle_ms = settle_ms
        self.candidate = level
        self.since = time.ticks_ms()

    def update(self, raw, now):
        # Every bounce restarts the wait: a level counts only after it has
        # held for settle_ms with no change at all.
        if raw != self.candidate:
            self.candidate = raw
            self.since = now
            return None
        if raw == self.stable or time.ticks_diff(now, self.since) < self.settle_ms:
            return None
        self.stable = raw
        return raw


class Sensor:
    """A driver sampled from the main loop without blocking it."""

    def __init__(self, name, spec, interval_ms):
        self.name = name
        self.spec = spec
        self.interval_ms = max(interval_ms, 2000)
        self.value = None
        self.error = ''
        self.at = None
        self.due = time.ticks_ms()

    def reading(self):
        out = {'driver': self.spec['driver'], 'value': self.value}
        if self.error:
            out['error'] = self.error
        if self.at is not None:
            out['age_s'] = time.ticks_diff(time.ticks_ms(), self.at) // 1000
        return out

    def store(self, value, error=''):
        self.value = value
        self.error = error
        self.at = time.ticks_ms()


class DhtSensor(Sensor):
    def __init__(self, name, spec, interval_ms):
        Sensor.__init__(self, name, spec, interval_ms)
        import dht
        cls = dht.DHT11 if spec['driver'] == 'dht11' else dht.DHT22
        self.dev = cls(machine.Pin(int(spec['pin'])))

    def poll(self, now):
        if time.ticks_diff(now, self.due) < 0:
            return False
        self.due = time.ticks_add(now, self.interval_ms)
        try:
            self.dev.measure()
            humidity = self.dev.humidity()
            if not 0 <= humidity <= 100:
                self.store(None, 'humidity outside 0..100%')
            else:
                self.store({'temperature': self.dev.temperature(), 'humidity': humidity})
        except Exception as e:
            self.store(None, 'read failed: %s' % e)
        return True


class Ds18b20Sensor(Sensor):
    """Starts a conversion, comes back 750 ms later for the result."""

    def __init__(self, name, spec, interval_ms):
        Sensor.__init__(self, name, spec, interval_ms)
        import ds18x20
        import onewire
        self.dev = ds18x20.DS18X20(onewire.OneWire(machine.Pin(int(spec['pin']))))
        self.converting = None

    def poll(self, now):
        if self.converting is None:
            if time.ticks_diff(now, self.due) < 0:
                return False
            self.due = time.ticks_add(now, self.interval_ms)
            try:
                self.roms = self.dev.scan()
                if not self.roms:
                    self.store(None, 'no DS18B20 on the bus')
                    return True
                self.dev.convert_temp()
                self.converting = now
            except Exception as e:
                self.store(None, 'read failed: %s' % e)
                return True
            return False
        if time.ticks_diff(now, self.converting) < DS18B20_CONVERT_MS:
            return False
        self.converting = None
        try:
            temps = [self.dev.read_temp(rom) for rom in self.roms]
            self.store({'temperature': temps[0]} if len(temps) == 1
                       else {'temperature': temps})
        except Exception as e:
            self.store(None, 'read failed: %s' % e)
        return True


def make_sensor(name, spec, interval_ms):
    driver = spec.get('driver')
    if driver in ('dht11', 'dht22'):
        return DhtSensor(name, spec, interval_ms)
    if driver == 'ds18b20':
        return Ds18b20Sensor(name, spec, interval_ms)
    raise BadParams('unknown driver %s (have: %s)' % (driver, ', '.join(DRIVERS)))


class Agent:
    def __init__(self, cfg):
        self.cfg = cfg
        self.dev = cfg['device']
        self.base = 'vynkor/' + self.dev['id']
        self.pins = {}
        self.objs = {}
        self.inputs = {}
        self.sensors = {}
        self.client = None
        self.boot_ms = time.ticks_ms()
        self.last_telemetry = 0
        self.reboot_pending = False
        self.recent_responses = []
        self.pending_response = None
        self.capabilities_dirty = True
        self.wdt = None
        self.online_at = self.boot_ms
        self.wifi_failures = 0

    def uptime(self):
        return time.ticks_diff(time.ticks_ms(), self.boot_ms) // 1000

    def wifi(self):
        return network.WLAN(network.STA_IF)

    def feed(self):
        if self.wdt is not None:
            self.wdt.feed()

    def nap(self, seconds):
        """time.sleep that keeps the ~2 s ESP8266 watchdog fed."""
        end = time.ticks_add(time.ticks_ms(), int(seconds * 1000))
        while time.ticks_diff(end, time.ticks_ms()) > 0:
            self.feed()
            time.sleep(0.1)

    def check_offline(self, now):
        limit = int(self.cfg.get('offline_reset_s', OFFLINE_RESET_S))
        if time.ticks_diff(now, self.online_at) > limit * 1000:
            log('offline for %ds, rebooting' % limit)
            machine.reset()

    def wifi_connect(self):
        w = self.cfg['wifi']
        sta = self.wifi()
        sta.active(True)
        try:
            network.hostname(self.dev['id'])
        except Exception:
            pass
        if sta.isconnected():
            self.wifi_failures = 0
            return True
        if self.wifi_failures and self.wifi_failures % WIFI_RADIO_RESET_EVERY == 0:
            log('wifi: restarting radio after %d failures' % self.wifi_failures)
            sta.disconnect()
            sta.active(False)
            self.nap(1)
            sta.active(True)
        sta.connect(w['ssid'], w['password'])
        for _ in range(200):
            if sta.isconnected():
                self.wifi_failures = 0
                return True
            self.nap(0.1)
        self.wifi_failures += 1
        return False

    def telemetry_ms(self):
        return int(self.cfg.get('telemetry_interval_s', 15)) * 1000

    def check_gpio(self, owner, num, mode):
        """Refuse GPIO that would brick the chip or is already taken."""
        if num in FLASH_PINS:
            raise BadParams('GPIO %d is wired to flash' % num)
        if mode in WRITABLE and num in INPUT_ONLY:
            raise BadParams('GPIO %d is input-only' % num)
        if mode == 'adc' and sys.platform == 'esp8266':
            if num != 0:
                raise BadParams('esp8266 has one ADC: use pin 0 (A0)')
            return  # A0 is not a GPIO, nothing to collide with
        for name in self.pins:
            if name != owner and int(self.pins[name]['pin']) == num and \
                    self.pins[name].get('mode') != 'adc':
                raise BadParams('GPIO %d is used by pin %s' % (num, name))
        for name in self.sensors:
            if name != owner and int(self.sensors[name].spec['pin']) == num:
                raise BadParams('GPIO %d is used by sensor %s' % (num, name))

    def setup_pin(self, name, spec, value=None):
        num = int(spec['pin'])
        mode = spec.get('mode', 'out')
        self.check_gpio(name, num, mode)
        self.release_pin(name)
        try:
            if mode == 'pwm':
                p = machine.PWM(machine.Pin(num))
                p.freq(int(spec.get('freq', 1000)))
                p.duty(int(value if value is not None else spec.get('default', 0)))
            elif mode == 'in':
                pull = machine.Pin.PULL_UP if spec.get('pull') == 'up' else None
                p = machine.Pin(num, machine.Pin.IN, pull)
            elif mode == 'adc':
                p = machine.ADC(0 if sys.platform == 'esp8266' else machine.Pin(num))
            elif mode == 'out':
                p = machine.Pin(num, machine.Pin.OUT)
            else:
                raise BadParams('unknown mode %s' % mode)
        except BadParams:
            raise
        except Exception as e:
            raise HardwareError('GPIO %d (%s): %s' % (num, mode, e))
        self.objs[name] = p
        self.pins[name] = spec
        self.capabilities_dirty = True
        if mode == 'in':
            self.inputs[name] = Debouncer(self.read_pin(name),
                                          int(spec.get('debounce_ms', 30)))
        if value is not None and mode == 'out':
            self.write_pin(name, value)

    def release_pin(self, name):
        obj = self.objs.pop(name, None)
        if obj is not None and self.pins[name].get('mode') == 'pwm':
            try:
                obj.deinit()
            except Exception:
                pass
        self.pins.pop(name, None)
        self.inputs.pop(name, None)
        self.capabilities_dirty = True

    def setup_sensor(self, name, spec):
        if 'pin' not in spec:
            raise BadParams('sensor %s needs a pin' % name)
        self.check_gpio(name, int(spec['pin']), 'sensor')
        if name in self.pins:
            raise BadParams('%s is already a pin' % name)
        try:
            self.sensors[name] = make_sensor(name, spec, self.telemetry_ms())
            self.capabilities_dirty = True
        except BadParams:
            raise
        except Exception as e:
            raise HardwareError('sensor %s: %s' % (name, e))

    def write_pin(self, name, value):
        spec = self.pins[name]
        mode = spec.get('mode', 'out')
        if mode not in WRITABLE:
            raise BadParams('pin %s is read-only (%s)' % (name, mode))
        if mode == 'pwm':
            duty = int(value)
            duty = 0 if duty < 0 else (1023 if duty > 1023 else duty)
            self.objs[name].duty(duty)
            return duty
        on = bool(value)
        if spec.get('active_low'):
            on = not on
        self.objs[name].value(1 if on else 0)
        return 1 if value else 0

    def read_pin(self, name):
        spec = self.pins[name]
        mode = spec.get('mode', 'out')
        if mode == 'pwm':
            return self.objs[name].duty()
        if mode == 'adc':
            return self.objs[name].read_u16()
        value = self.objs[name].value()
        if spec.get('active_low'):
            value = 0 if value else 1
        return value

    def public_config(self):
        cfg = json.loads(json.dumps(self.cfg))
        if cfg.get('wifi'):
            cfg['wifi']['password'] = '***'
        if cfg.get('mqtt'):
            cfg['mqtt']['password'] = '***'
        return cfg

    def config_set(self, params):
        self.capabilities_dirty = True
        """Add, replace or (with null) remove pins and sensors; persist."""
        if 'telemetry_interval_s' in params:
            self.cfg['telemetry_interval_s'] = int(params['telemetry_interval_s'])
        for name, spec in (params.get('sensors') or {}).items():
            self.sensors.pop(name, None)
            if spec is not None:
                self.setup_sensor(name, spec)
        for name, spec in (params.get('pins') or {}).items():
            if spec is None:
                if name in self.pins:
                    self.release_pin(name)
            else:
                self.setup_pin(name, spec, spec.get('default'))
        pins = {}
        for name in self.pins:
            spec = self.pins[name]
            keep = {'pin': int(spec['pin']), 'mode': spec.get('mode', 'out')}
            for key in ('active_low', 'default', 'freq', 'pull', 'debounce_ms'):
                if key in spec:
                    keep[key] = spec[key]
            pins[name] = keep
        sensors = {}
        for name in self.sensors:
            spec = self.sensors[name].spec
            sensors[name] = {'driver': spec['driver'], 'pin': int(spec['pin'])}
        self.cfg['pins'] = pins
        self.cfg['sensors'] = sensors
        save_overrides({
            'v': OVERRIDE_FORMAT,
            'pins': pins,
            'sensors': sensors,
            'telemetry_interval_s': self.cfg.get('telemetry_interval_s', 15),
        })
        return {'pins': list(pins.keys()),
                'sensors': list(sensors.keys()),
                'telemetry_interval_s': self.cfg.get('telemetry_interval_s', 15)}

    def property_value(self, params, write):
        name = params.get('name')
        if not valid_property_name(name):
            raise BadParams('name must be an advertised property identifier')
        if name in self.pins:
            mode = self.pins[name].get('mode', 'out')
            if write:
                value = params.get('value')
                if mode == 'out' and type(value) is bool:
                    self.write_pin(name, value)
                elif mode == 'pwm' and type(value) is int and 0 <= value <= 1023:
                    self.write_pin(name, value)
                else:
                    raise BadParams('property is read-only or value has the wrong type or range')
            value = self.read_pin(name)
            return {'name': name, 'value': bool(value) if mode in ('in', 'out') else value}
        sensor_name, _, field = name.rpartition('.')
        sensor = self.sensors.get(sensor_name)
        if sensor is None:
            raise UnknownPin(name)
        if write:
            raise BadParams('sensor properties are read-only')
        value = sensor.reading()['value']
        driver = sensor.spec['driver']
        if driver in ('dht11', 'dht22') and field in ('temperature', 'humidity'):
            value = value.get(field) if value is not None else None
        elif driver == 'ds18b20' and field == 'temperatures':
            value = value.get('temperature') if value is not None else None
            if value is not None and not isinstance(value, list):
                value = [value]
        else:
            raise UnknownPin(name)
        if value is None:
            raise HardwareError(sensor.reading()['error'] or 'property has no reading yet')
        return {'name': name, 'value': value}

    def publish_capabilities(self):
        properties = []
        profiles = []
        for name, pin in self.pins.items():
            if not valid_property_name(name):
                continue
            mode = pin.get('mode', 'out')
            value_type = 'boolean' if mode in ('in', 'out') else 'integer'
            prop = {'name': name, 'type': value_type,
                    'access': 'read_write' if mode in WRITABLE else 'read'}
            if mode in ('pwm', 'adc'):
                prop['minimum'] = 0
                prop['maximum'] = 1023 if mode == 'pwm' else 65535
            prop['telemetry'] = {'stream': 'input' if mode == 'in' else 'pins', 'path': '/' + name}
            properties.append(prop)
        for name, sensor in self.sensors.items():
            driver = sensor.spec['driver']
            fields = (('temperatures', 'array', 'temperature', 'Cel'),) if driver == 'ds18b20' else (
                ('temperature', 'number', 'temperature', 'Cel'),
                ('humidity', 'number', 'relative_humidity', '%'),
            )
            for field, value_type, semantic, unit in fields:
                key = name + '.' + field
                if key in self.pins or not valid_property_name(key):
                    continue
                prop = {'name': key, 'type': value_type, 'access': 'read',
                        'semantic': semantic, 'unit': unit}
                if field == 'humidity':
                    prop['minimum'], prop['maximum'] = 0, 100
                if field in ('temperature', 'humidity') and len(profiles) < 16:
                    profiles.append({'id': 'vdp.' + field + '.1', 'prefix': name})
                prop['telemetry'] = {'stream': 'sensors', 'path': '/' + name + '/value/' + field}
                properties.append(prop)
        commands = [{'name': name} for name in COMMANDS]
        if any(prop['access'] == 'read_write' for prop in properties):
            commands.append({'name': 'set_property'})
        if any(prop['type'] == 'boolean' and prop['access'] == 'read_write' for prop in properties):
            commands.append({'name': 'toggle_property'})
        descriptor = json.dumps({
            'v': 1, 'device_id': self.dev['id'], 'properties': properties,
            'commands': commands,
            'profiles': profiles,
            'streams': ['pins', 'sensors', 'input'],
        }).encode()
        if len(properties) > 64 or len(descriptor) > MAX_DESCRIPTOR_BYTES:
            log('VDP descriptor too large; clearing broker advertisement')
            descriptor = b''
        self.client.publish(self.base + '/capabilities', descriptor, retain=True, qos=1)
        self.capabilities_dirty = False

    def dispatch(self, command, params):
        if command in ('get_property', 'set_property'):
            return self.property_value(params, command == 'set_property')
        if command == 'toggle_property':
            name = params.get('name')
            if not valid_property_name(name):
                raise BadParams('name must be an advertised property identifier')
            pin = self.pins.get(name)
            if pin is None or pin.get('mode', 'out') != 'out' or 'value' in params:
                raise BadParams('toggle_property requires a writable boolean and no value')
            return self.property_value({'name': name, 'value': not self.read_pin(name)}, True)
        if command == 'ping':
            return {'pong': True, 'uptime_s': self.uptime()}
        if command == 'config_get':
            return {'config': self.public_config()}
        if command == 'config_set':
            return self.config_set(params)
        if command == 'reboot':
            self.reboot_pending = True
            return {'rebooting': True}
        if command == 'ota_update':
            raise BadParams('ota_update is not supported by this firmware')
        raise UnknownCommand(command)

    def response(self, msg_id, code, error, data, started):
        return json.dumps({
            'v': 1,
            'msg_id': msg_id,
            'error_code': code,
            'error': error,
            'data': data,
            'execution_ms': time.ticks_diff(time.ticks_ms(), started),
        }).encode()

    def send_pending_response(self):
        if self.pending_response is not None:
            self.client.publish(self.base + '/response', self.pending_response, qos=1)
            self.pending_response = None

    def command_response(self, payload):
        started = time.ticks_ms()
        msg_id = None
        code, error, data = 0, '', {}
        try:
            request = json.loads(payload)
            if not isinstance(request, dict):
                raise BadParams('command must be an object')
            if type(request.get('v')) is not int or request['v'] != 1:
                raise BadParams('command requires VDP version 1')
            raw_id = request.get('msg_id')
            if not isinstance(raw_id, str) or len(raw_id) > 64 or not raw_id.strip():
                raise BadParams('command requires a msg_id of 1-64 characters')
            msg_id = raw_id
            for previous_id, response in self.recent_responses:
                if previous_id == msg_id:
                    return response
            params = request.get('params')
            if params is None:
                params = {}
            if not isinstance(params, dict):
                raise BadParams('params must be an object')
            data = self.dispatch(request.get('command'), params)
        except UnknownCommand as e:
            code, error = e.code, 'unknown command: %s' % e
        except UnknownPin as e:
            code, error = e.code, 'unknown property: %s' % e
        except (BadParams, HardwareError) as e:
            code, error = e.code, str(e)
        except ValueError as e:
            code, error = 1, 'bad request: %s' % e
        except Exception as e:
            log('command: %s' % e)
            code, error = 6, 'internal: %s' % e
        response = self.response(msg_id, code, error, data, started)
        if msg_id is not None:
            cached = response
            if len(cached) > MAX_CACHED_RESPONSE_BYTES:
                cached = self.response(
                    msg_id, 6, 'duplicate command: previous response too large to replay', {}, started)
            if len(self.recent_responses) >= RECENT_COMMANDS:
                self.recent_responses.pop(0)
            self.recent_responses.append((msg_id, cached))
        return response

    def on_command(self, payload):
        self.pending_response = self.command_response(payload)
        self.send_pending_response()

    def receive_command(self, message):
        topic, payload, packet_id, retained = message
        if topic == self.base + '/command' and not retained:
            self.on_command(payload)
        self.client.acknowledge(packet_id)
        self.finish_reboot()

    def finish_reboot(self):
        if self.reboot_pending and self.pending_response is None:
            machine.reset()

    def publish_status(self, online):
        sta = self.wifi()
        message = {
            'v': 1,
            'online': online,
            'device_id': self.dev['id'],
            'device_type': self.dev.get('type', 'actuator'),
            'firmware_name': self.dev.get('firmware', 'vynkor-gpio'),
            'firmware_version': VERSION,
            'chip_id': sys.platform,
            'ip_address': sta.ifconfig()[0] if sta.isconnected() else '',
            'wifi_rssi': sta.status('rssi') if sta.isconnected() else 0,
            'uptime_s': self.uptime(),
        }
        self.client.publish(self.base + '/status', json.dumps(message), retain=True)

    def publish_stream(self, stream, data):
        message = {
            'v': 1,
            'stream': stream,
            'data': data,
            'uptime_s': self.uptime(),
        }
        self.client.publish(self.base + '/telemetry', json.dumps(message))

    def publish_telemetry(self):
        if self.pins:
            data = {}
            for name in self.pins:
                mode = self.pins[name].get('mode', 'out')
                if mode != 'in':
                    raw = self.read_pin(name)
                    data[name] = bool(raw) if mode == 'out' else raw
            if data:
                self.publish_stream('pins', data)
        if self.sensors:
            data = {}
            for name in self.sensors:
                sensor = self.sensors[name]
                reading = sensor.reading()
                if sensor.spec['driver'] == 'ds18b20' and reading['value'] is not None:
                    value = reading['value']['temperature']
                    reading['value'] = {'temperatures': value if isinstance(value, list) else [value]}
                data[name] = reading
            self.publish_stream('sensors', data)

    def poll_inputs(self, now):
        """Debounced digital inputs; each settled change goes out at once."""
        changed = {}
        for name in self.inputs:
            level = self.inputs[name].update(self.read_pin(name), now)
            if level is not None:
                changed[name] = bool(level)
        if changed and self.client is not None:
            self.publish_stream('input', changed)

    def poll_sensors(self, now):
        for name in self.sensors:
            self.sensors[name].poll(now)

    def mqtt_connect(self):
        m = self.cfg['mqtt']
        will = json.dumps({
            'v': 1,
            'online': False,
            'device_id': self.dev['id'],
            'firmware_name': self.dev.get('firmware', 'vynkor-gpio'),
        })
        client = mqtt.MQTTClient(
            self.dev['id'], m['host'], m.get('port', 1883),
            m.get('user') or None, m.get('password') or None,
            m.get('keepalive', 30), self.base + '/status', will, self.feed)
        try:
            client.connect()
            client.subscribe(self.base + '/command', qos=1)
        except Exception:
            client.close()
            raise
        self.client = client
        self.send_pending_response()
        self.finish_reboot()
        self.last_telemetry = time.ticks_ms()
        self.publish_capabilities()
        self.publish_status(True)
        log('mqtt connected %s:%d' % (m['host'], m.get('port', 1883)))

    def setup(self):
        for name in self.cfg.get('pins', {}):
            try:
                self.setup_pin(name, self.cfg['pins'][name],
                               self.cfg['pins'][name].get('default', 0))
            except Exception as e:
                log('pin %s: %s' % (name, e))
        for name in self.cfg.get('sensors', {}):
            try:
                self.setup_sensor(name, self.cfg['sensors'][name])
            except Exception as e:
                log('sensor %s: %s' % (name, e))

    def run(self):
        self.setup()
        # Cannot be stopped once started; boot.py leaves a Ctrl-C window
        # before this for REPL access.
        self.wdt = machine.WDT()
        self.online_at = time.ticks_ms()
        last_err = None
        while True:
            try:
                self.feed()
                now = time.ticks_ms()
                self.check_offline(now)
                self.poll_sensors(now)
                if not self.wifi().isconnected():
                    if not self.wifi_connect():
                        if last_err != 'wifi down':
                            log('wifi down')
                            last_err = 'wifi down'
                        self.nap(2)
                        continue
                if self.client is None:
                    self.mqtt_connect()
                    last_err = None
                self.poll_inputs(now)
                message = self.client.receive()
                self.online_at = time.ticks_ms()
                if message:
                    self.receive_command(message)
                if self.capabilities_dirty:
                    self.publish_capabilities()
                if time.ticks_diff(time.ticks_ms(), self.last_telemetry) > \
                        self.telemetry_ms():
                    self.last_telemetry = time.ticks_ms()
                    self.publish_telemetry()
            except Exception as e:
                text = 'loop: %s' % e
                if text != last_err:
                    log(text)
                    last_err = text
                if self.client is not None:
                    self.client.close()
                self.client = None
                self.nap(3)
            time.sleep(0.02)


def main():
    Agent(load_config()).run()
