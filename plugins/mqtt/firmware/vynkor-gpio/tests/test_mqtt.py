"""mqtt.py against a scripted socket.

    python3 -m unittest discover -s tests
"""

import time
import unittest
from unittest.mock import patch

from support import clock  # sets import paths and the fake ticks

import mqtt  # noqa: E402


def publish(topic, payload, qos=0, pid=1, retain=False, duplicate=False):
    t = topic.encode()
    packet_id = pid.to_bytes(2, 'big') if qos else b''
    body = bytes([len(t) >> 8, len(t) & 0xFF]) + t + packet_id + payload
    return bytes([0x30 | (qos << 1) | int(retain) | (int(duplicate) << 3)]) + mqtt._rl(len(body)) + body


class FakeSocket:
    """recv() hands out the scripted chunks, then times out like a quiet link."""

    def __init__(self, chunks):
        self.chunks = list(chunks)
        self.sent = b''

    def recv(self, n):
        if not self.chunks:
            raise OSError(110)
        chunk = self.chunks.pop(0)
        if isinstance(chunk, Exception):
            raise chunk
        return chunk

    def sendall(self, data):
        self.sent += data

    def close(self):
        pass


def client(chunks, keepalive=10):
    c = mqtt.MQTTClient('dev', '127.0.0.1', keepalive=keepalive)
    c.sock = FakeSocket(chunks)
    clock[0] = 1000
    c.last_ping = c.last_rx = clock[0]
    return c


class Check(unittest.TestCase):
    def test_micropython_tls_nonblocking_stream_io(self):
        class TlsStream:
            sent = b''
            reads = iter((None, b'broker frame'))
            writes = iter((None, 2, 3))

            def read(self, _size):
                return next(self.reads)

            def write(self, data):
                sent = next(self.writes)
                if sent is not None:
                    self.sent += data[:sent]
                return sent

        class Poller:
            def register(self, *args):
                pass

            def poll(self, _timeout):
                return [True]

        c = client([])
        c.sock = TlsStream()
        c.read_poller = Poller()
        self.assertFalse(c._fill())
        self.assertTrue(c._fill())
        self.assertEqual(c.buf, b'broker frame')
        with patch('select.poll', Poller):
            c._send(b'hello')
        self.assertEqual(c.sock.sent, b'hello')

    def test_qos_one_delivery_can_be_acknowledged_after_processing(self):
        c = client([publish('a/command', b'1', qos=1, pid=42),
                    publish('a/command', b'1', qos=1, pid=42, duplicate=True)])
        first = c.receive()
        self.assertEqual(first, ('a/command', b'1', b'\x00\x2a', False))
        self.assertEqual(c.sock.sent, b'')
        c.acknowledge(first[2])
        self.assertEqual(c.receive(), first)
        self.assertEqual(c.sock.sent, b'\x40\x02\x00\x2a')

    def test_qos_one_publish_waits_for_matching_puback_and_queues_commands(self):
        c = client([b'\x40\x02\x00\x02', publish('a/command', b'queued', qos=1),
                    b'\x40\x02\x00\x01'])
        c.publish('a/response', b'answer', qos=1)
        self.assertEqual(c.sock.sent, publish('a/response', b'answer', qos=1))
        self.assertEqual(c.receive(), ('a/command', b'queued', b'\x00\x01', False))

    def test_missing_puback_times_out_and_feeds_watchdog(self):
        c = client([])
        def feed():
            clock[0] += 100
        c.idle = feed
        with self.assertRaisesRegex(OSError, 'timeout waiting for MQTT acknowledgement'):
            c.publish('a/response', b'answer', qos=1)
        self.assertGreaterEqual(clock[0], 4000)

    def test_subscribe_checks_granted_qos_and_does_not_use_packet_id_zero(self):
        c = client([b'\x90\x03\x00\x01\x01', b'\x90\x03\x00\x02\x00'])
        c.pid = 65535
        c.subscribe('a/command', qos=1)
        self.assertEqual(c.sock.sent, b'\x82\x0e\x00\x01\x00\x09a/command\x01')
        with self.assertRaisesRegex(OSError, 'did not grant'):
            c.subscribe('a/command', qos=1)

    def test_two_publishes_in_one_recv_are_both_delivered(self):
        c = client([publish('a/command', b'1') + publish('a/command', b'2')])
        self.assertEqual(c.check(), ('a/command', b'1'))
        self.assertEqual(c.check(), ('a/command', b'2'))
        self.assertIsNone(c.check())

    def test_publish_split_across_recvs_is_reassembled(self):
        packet = publish('a/command', b'hello')
        c = client([packet[:5], packet[5:]])
        self.assertIsNone(c.check())
        self.assertEqual(c.check(), ('a/command', b'hello'))

    def test_silent_broker_is_detected(self):
        c = client([])
        clock[0] += 14000
        c.check()  # within 1.5x keepalive: still fine, sends a ping
        self.assertIn(b'\xc0\x00', c.sock.sent)
        clock[0] += 2000
        with self.assertRaises(OSError) as raised:
            c.check()
        self.assertIn('keepalive timeout', str(raised.exception))

    def test_pingresp_keeps_the_link_alive(self):
        c = client([])
        for _ in range(10):
            clock[0] += 5000
            c.sock.chunks.append(b'\xd0\x00')  # PINGRESP
            c.check()

    def test_connection_reset_is_raised_not_swallowed(self):
        c = client([OSError(104)])
        with self.assertRaises(OSError):
            c.check()

    def test_closed_socket_is_raised(self):
        c = client([b''])
        with self.assertRaises(OSError):
            c.check()


if __name__ == '__main__':
    unittest.main()
