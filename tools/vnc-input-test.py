#!/usr/bin/env python3
"""CI helper: once the guest says it is ready, connects to Innkeep's VNC
server, types "innkeep" + Enter and clicks at (400, 300).

    vnc-input-test.py <host:port> <guest-log>
"""
import socket
import struct
import sys
import time

KEYSYMS = [ord(c) for c in "innkeep"] + [0xFF0D]


def main():
    host, port = sys.argv[1].rsplit(":", 1)
    log = sys.argv[2]
    deadline = time.time() + 180
    while time.time() < deadline:
        try:
            if b"ready for vnc input" in open(log, "rb").read():
                break
        except FileNotFoundError:
            pass
        time.sleep(0.5)
    else:
        sys.exit("guest never became ready")

    s = socket.create_connection((host, int(port)))
    s.recv(12)
    s.sendall(b"RFB 003.008\n")
    s.recv(2)
    s.sendall(b"\x01")
    s.recv(4)
    s.sendall(b"\x01")
    init = s.recv(24)
    w, h = struct.unpack(">HH", init[:4])
    print(f"vnc-input-test: server screen {w}x{h}")
    for sym in KEYSYMS:
        s.sendall(struct.pack(">BBxxI", 4, 1, sym))
        time.sleep(0.05)
        s.sendall(struct.pack(">BBxxI", 4, 0, sym))
        time.sleep(0.05)
    time.sleep(1)
    s.sendall(struct.pack(">BBHH", 5, 0, 400, 300))
    s.sendall(struct.pack(">BBHH", 5, 1, 400, 300))
    s.sendall(struct.pack(">BBHH", 5, 0, 400, 300))
    time.sleep(2)
    s.close()
    print("vnc-input-test: sent keys and click")


if __name__ == "__main__":
    main()
