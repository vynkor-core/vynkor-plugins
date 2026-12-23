import socket
import time

ACK_TIMEOUT_MS = 3000
MAX_PACKET_BYTES = 4096
MAX_INBOX_BYTES = 4096
MAX_INBOX_MESSAGES = 8


def _rl(n):
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def _str(s):
    b = s.encode()
    return bytes([len(b) >> 8, len(b) & 0xFF]) + b


class MQTTClient:
    def __init__(self, client_id, host, port=1883, user=None, password=None,
                 keepalive=30, will_topic=None, will_msg=None, idle=None,
                 tls_context=None, server_hostname=None):
        self.client_id = client_id
        self.host = host
        self.port = port
        self.user = user
        self.password = password
        self.keepalive = keepalive
        self.will_topic = will_topic
        self.will_msg = will_msg
        self.tls_context = tls_context
        self.server_hostname = server_hostname or host
        self.sock = None
        self.read_poller = None
        self.buf = b''
        self.pid = 0
        self.last_ping = 0
        self.last_rx = 0
        self.inbox = []
        self.inbox_bytes = 0
        # Called while a broker acknowledgement is pending.
        self.idle = idle or (lambda: None)

    def _connect_packet(self):
        flags = 0x02
        payload = _str(self.client_id)
        if self.will_topic:
            flags |= 0x04 | 0x20
            payload += _str(self.will_topic) + _str(self.will_msg or '')
        if self.user is not None:
            flags |= 0x80
            payload += _str(self.user)
            if self.password is not None:
                flags |= 0x40
                payload += _str(self.password)
        head = b'\x00\x04MQTT\x04' + bytes([flags]) + bytes(
            [self.keepalive >> 8, self.keepalive & 0xFF])
        body = head + payload
        return b'\x10' + _rl(len(body)) + body

    def connect(self, timeout=10, tcp_timeout=1.5):
        # tcp_timeout stays under the ESP8266 watchdog (~2.2 s): a blocking
        # connect cannot feed it. getaddrinfo blocks too, so use an IP.
        addr = socket.getaddrinfo(self.host, self.port, socket.AF_INET, socket.SOCK_STREAM)[0][-1]
        s = socket.socket()
        s.settimeout(tcp_timeout)
        try:
            s.connect(addr)
            if self.tls_context is not None:
                s = self.tls_context.wrap_socket(s, server_hostname=self.server_hostname)
            if hasattr(s, 'settimeout'):
                s.settimeout(0.05)
            else:
                # MicroPython SSL streams expose setblocking and poll, not settimeout.
                import select
                s.setblocking(False)
                self.read_poller = select.poll()
                self.read_poller.register(s, select.POLLIN)
        except Exception:
            s.close()
            raise
        self.sock = s
        self.buf = b''
        self.inbox = []
        self.inbox_bytes = 0
        self._send(self._connect_packet())

        started = time.ticks_ms()
        while time.ticks_diff(time.ticks_ms(), started) < timeout * 1000:
            self.idle()
            pkt = self._next()
            if pkt is None:
                self._fill()
                continue
            if pkt[0] & 0xF0 == 0x20:
                if len(pkt[1]) > 1 and pkt[1][1] == 0:
                    self.last_ping = self.last_rx = time.ticks_ms()
                    return True
                raise OSError('CONNACK refused: %d' % (pkt[1][1] if len(pkt[1]) > 1 else -1))
        raise OSError('CONNACK timeout')

    def _send(self, data):
        if self.read_poller is None:
            self.sock.sendall(data)
            return
        import select
        started = time.ticks_ms()
        poller = None
        while data:
            try:
                sent = self.sock.write(data)
            except OSError as e:
                if not e.args or e.args[0] != 11:
                    raise
                sent = None
            if sent:
                data = data[sent:]
                continue
            self.idle()
            remaining = ACK_TIMEOUT_MS - time.ticks_diff(time.ticks_ms(), started)
            if remaining <= 0:
                raise OSError('TLS socket write stalled')
            if poller is None:
                poller = select.poll()
                poller.register(self.sock, select.POLLOUT)
            poller.poll(min(50, remaining))

    def _fill(self):
        if self.read_poller is not None and not self.read_poller.poll(50):
            return False
        try:
            data = self.sock.recv(512) if self.read_poller is None else self.sock.read(512)
        except OSError as e:
            if e.__class__.__name__ == 'TimeoutError' or e.args and e.args[0] in (11, 110):
                return False
            raise
        if data is None:
            return False  # MicroPython nonblocking stream has no bytes available.
        if not data:
            raise OSError('connection closed')
        self.buf += data
        self.last_rx = time.ticks_ms()
        return True

    def _next(self):
        b = self.buf
        if len(b) < 2:
            return None
        mult = 1
        rl = 0
        i = 1
        while True:
            if i >= len(b):
                return None
            d = b[i]
            rl += (d & 0x7F) * mult
            mult *= 128
            i += 1
            if not d & 0x80:
                break
            if mult > 2097152:
                raise OSError('bad remaining length')
        if rl > MAX_PACKET_BYTES:
            raise OSError('MQTT packet exceeds receive limit')
        if len(b) < i + rl:
            return None
        body = b[i:i + rl]
        self.buf = b[i + rl:]
        return b[0], body

    def _packet_id(self):
        self.pid = self.pid % 65535 + 1
        return bytes([self.pid >> 8, self.pid & 0xFF])

    def publish(self, topic, payload, retain=False, qos=0):
        if qos not in (0, 1):
            raise ValueError('only MQTT QoS 0 and 1 are supported')
        if isinstance(payload, str):
            payload = payload.encode()
        packet_id = self._packet_id() if qos else b''
        body = _str(topic) + packet_id + payload
        header = 0x30 | (qos << 1) | int(retain)
        self._send(bytes([header]) + _rl(len(body)) + body)
        if qos:
            self._wait_ack(0x40, packet_id, 2)

    def subscribe(self, topic, qos=0):
        if qos not in (0, 1):
            raise ValueError('only MQTT QoS 0 and 1 are supported')
        packet_id = self._packet_id()
        body = packet_id + _str(topic) + bytes([qos])
        self._send(b'\x82' + _rl(len(body)) + body)
        ack = self._wait_ack(0x90, packet_id, 3)
        if ack[2] != qos:
            raise OSError('broker did not grant the requested subscription QoS')

    def ping(self):
        self._send(b'\xc0\x00')
        self.last_ping = time.ticks_ms()

    def _wait_ack(self, kind, packet_id, size):
        started = time.ticks_ms()
        while time.ticks_diff(time.ticks_ms(), started) < ACK_TIMEOUT_MS:
            self.idle()
            pkt = self._next()
            if pkt is None:
                self._fill()
                self._keepalive()
                continue
            header, body = pkt
            if header == kind and body[:2] == packet_id:
                if len(body) != size:
                    raise OSError('malformed MQTT acknowledgement')
                return body
            self._handle_packet(header, body)
        raise OSError('timeout waiting for MQTT acknowledgement')

    def _handle_packet(self, header, body):
        kind = header & 0xF0
        if kind == 0xE0:
            raise OSError('broker disconnected')
        if kind != 0x30:
            return
        qos = (header >> 1) & 3
        if qos not in (0, 1) or len(body) < 2:
            raise OSError('invalid MQTT PUBLISH')
        tlen = (body[0] << 8) | body[1]
        off = 2 + tlen
        payload_start = off + 2 * qos
        if not tlen or payload_start > len(body):
            raise OSError('invalid MQTT PUBLISH topic length')
        packet_id = body[off:payload_start]
        if qos and packet_id == b'\x00\x00':
            raise OSError('invalid MQTT PUBLISH packet ID')
        size = len(body) - payload_start + tlen
        if (len(self.inbox) >= MAX_INBOX_MESSAGES or
                self.inbox_bytes + size > MAX_INBOX_BYTES):
            raise OSError('MQTT inbox full')
        self.inbox.append((
            body[2:off].decode(), body[payload_start:], packet_id, bool(header & 1), size))
        self.inbox_bytes += size

    def _keepalive(self):
        now = time.ticks_ms()
        # We ping every keepalive/2, so silence past 1.5x keepalive means the
        # link is dead even if the socket has not noticed (half-open TCP).
        if time.ticks_diff(now, self.last_rx) > self.keepalive * 1500:
            raise OSError('keepalive timeout: broker silent')
        if time.ticks_diff(now, self.last_ping) > self.keepalive * 500:
            self.ping()

    def receive(self):
        """Return (topic, payload, packet_id, retained), for manual acknowledgement."""
        if not self.inbox:
            self._fill()
        while True:
            pkt = self._next()
            if pkt is None:
                break
            self._handle_packet(*pkt)
        self._keepalive()
        if self.inbox:
            topic, payload, packet_id, retained, size = self.inbox.pop(0)
            self.inbox_bytes -= size
            return topic, payload, packet_id, retained
        return None

    def acknowledge(self, packet_id):
        if packet_id:
            self._send(b'\x40\x02' + packet_id)

    def check(self):
        """Read one message and acknowledge it immediately."""
        message = self.receive()
        if message is not None:
            topic, payload, packet_id, _ = message
            self.acknowledge(packet_id)
            return topic, payload
        return None

    def disconnect(self):
        try:
            if self.sock is not None:
                self._send(b'\xe0\x00')
        finally:
            self.close()

    def close(self):
        self.read_poller = None
        try:
            self.sock.close()
        except Exception:
            pass
        self.sock = None
