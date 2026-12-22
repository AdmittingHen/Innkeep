#!/usr/bin/env python3
"""CI helper for user networking: the host's side. Serves UDP echo on
127.0.0.1:5555 and a TCP banner/ping-pong on 127.0.0.1:5556 (the guest
reaches both through its gateway, 10.0.2.2), then, once the guest says it
is listening, connects to the forwarded port and prints what it got.

    usernet-host-test.py <guest-log> <forwarded-port>
"""
import socket
import sys
import threading
import time

log, fwd_port = sys.argv[1], int(sys.argv[2])


def udp_echo():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", 5555))
    while True:
        data, addr = s.recvfrom(2048)
        s.sendto(data + b"-ECHO", addr)


def tcp_server():
    l = socket.socket()
    l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    l.bind(("127.0.0.1", 5556))
    l.listen()
    while True:
        c, _ = l.accept()
        c.sendall(b"INNKEEP-TCP-HELLO\n")
        if c.recv(16).startswith(b"ping"):
            c.sendall(b"pong\n")
        c.close()


threading.Thread(target=udp_echo, daemon=True).start()
threading.Thread(target=tcp_server, daemon=True).start()

deadline = time.time() + 240
while time.time() < deadline:
    try:
        if b"usernet listening" in open(log, "rb").read():
            break
    except FileNotFoundError:
        pass
    time.sleep(0.3)
else:
    sys.exit("usernet-host-test: the guest never listened")
time.sleep(0.5)
s = socket.create_connection(("127.0.0.1", fwd_port), timeout=10)
print("usernet-host-test: forwarded port says:", s.recv(64).decode().strip())
