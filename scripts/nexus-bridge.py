#!/usr/bin/env python3
"""Loopback bridge between the Nexus GDK shim and xodus-service.

Mirrors `startXodusBridge` in nexus-launcher (src/main/xodus-service.ts): the
game's xgameruntime shim connects to 127.0.0.1:<port>, sends a 64-byte ASCII
hex key as its first bytes, and from then on speaks the service protocol. The
bridge authenticates those bytes, strips them, and splices the connection onto
the service's unix socket.

Usage: nexus-bridge.py <xodus.sock>
Prints "<port> <key>" on stdout once listening, then serves until killed.
"""
import os
import secrets
import socket
import sys
import threading

KEY_LEN = 64


def splice(client: socket.socket, upstream: socket.socket) -> None:
    def pump(src: socket.socket, dst: socket.socket) -> None:
        try:
            while True:
                chunk = src.recv(65536)
                if not chunk:
                    break
                dst.sendall(chunk)
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    t1 = threading.Thread(target=pump, args=(client, upstream), daemon=True)
    t2 = threading.Thread(target=pump, args=(upstream, client), daemon=True)
    t1.start()
    t2.start()
    t1.join()
    t2.join()


def handle(client: socket.socket, socket_path: str, expected: bytes) -> None:
    upstream = None
    try:
        client.settimeout(10.0)
        received = b""
        while len(received) < KEY_LEN:
            chunk = client.recv(4096)
            if not chunk:
                return
            received += chunk
        if not secrets.compare_digest(received[:KEY_LEN], expected):
            return
        remainder = received[KEY_LEN:]
        client.settimeout(None)

        upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        upstream.connect(socket_path)
        if remainder:
            upstream.sendall(remainder)
        splice(client, upstream)
    except OSError:
        pass
    finally:
        if upstream is not None:
            try:
                upstream.close()
            except OSError:
                pass
        try:
            client.close()
        except OSError:
            pass


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: nexus-bridge.py <xodus.sock>", file=sys.stderr)
        return 2
    socket_path = sys.argv[1]
    key = secrets.token_hex(32)          # 64 ASCII hex characters
    expected = key.encode("ascii")

    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", 0))
    server.listen(16)
    port = server.getsockname()[1]
    print(f"{port} {key}", flush=True)

    while True:
        try:
            client, _ = server.accept()
        except OSError:
            return 0
        threading.Thread(target=handle, args=(client, socket_path, expected), daemon=True).start()


if __name__ == "__main__":
    sys.exit(main())
