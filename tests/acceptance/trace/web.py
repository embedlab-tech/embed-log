"""A browser's side of the running program: HTTP and a small WebSocket client, both from the standard library."""
import base64
import http.client
import json
import os
import socket
import threading
import time
import urllib.parse


def get(port, path, timeout=10):
    """(status, JSON) of a GET."""
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        connection.request("GET", path)
        answer = connection.getresponse()
        body = answer.read()
        try:
            return answer.status, json.loads(body)
        except ValueError:
            raise AssertionError(f"{path}: {answer.status}, not JSON: {body[:200]!r}") from None
    finally:
        connection.close()


def trace_path(session, source=None, question=None, **fields):
    parts = [p if p in ("..",) else urllib.parse.quote(p, safe="") for p in (session, source, question) if p is not None]
    query = urllib.parse.urlencode({k: v for k, v in fields.items() if v is not None})
    return "/api/v1/trace/" + "/".join(parts) + ("?" + query if query else "")


class Socket:
    """`/ws`. With reads=False it connects and never reads, like a browser that hangs."""

    def __init__(self, port, reads=True):
        self.messages, self.closed = [], False  # (monotonic time, JSON)
        self.socket = socket.socket()
        if not reads:
            self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        self.socket.connect(("127.0.0.1", port))
        key = base64.b64encode(os.urandom(16)).decode()
        self.socket.sendall((f"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                             f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        self.file = self.socket.makefile("rb")
        assert b"101" in self.file.readline()
        if reads:
            while self.file.readline() != b"\r\n":
                pass
            threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        try:
            while True:
                head = self.file.read(2)
                size = head[1] & 127
                if size > 125:
                    size = int.from_bytes(self.file.read(2 if size == 126 else 8), "big")
                data = self.file.read(size)
                if head[0] & 15 == 1:
                    self.messages.append((time.monotonic(), json.loads(data)))
                elif head[0] & 15 == 8:
                    break
        except (OSError, IndexError, ValueError):
            pass
        self.closed = True

    def of(self, kind):
        return [(t, m) for t, m in list(self.messages) if m.get("type") == kind]

    def close(self):
        self.socket.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
