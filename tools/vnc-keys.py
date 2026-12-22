#!/usr/bin/env python3
"""CI helper: waits until <text> appears in the guest log, then presses the
given keys (X11 keysym numbers, e.g. 0xff0d for Enter) through Innkeep's
VNC server, one every half second.

    vnc-keys.py <host:port> <guest-log> <text> <keysym>...
"""
import socket
import struct
import sys
import time


def main():
    host, port = sys.argv[1].rsplit(":", 1)
    log, text = sys.argv[2], sys.argv[3].encode()
    keys = [int(k, 0) for k in sys.argv[4:]]
    deadline = time.time() + 120
    while time.time() < deadline:
        try:
            if text in open(log, "rb").read():
                break
        except FileNotFoundError:
            pass
        time.sleep(0.5)
    else:
        sys.exit(f"vnc-keys: never saw {text!r}")
    s = socket.create_connection((host, int(port)))
    s.recv(12)
    s.sendall(b"RFB 003.008\n")
    s.recv(2)
    s.sendall(b"\x01")
    s.recv(4)
    s.sendall(b"\x01")
    s.recv(64)
    time.sleep(1)
    for k in keys:
        s.sendall(struct.pack(">BBxxI", 4, 1, k))
        time.sleep(0.1)
        s.sendall(struct.pack(">BBxxI", 4, 0, k))
        time.sleep(0.5)
    time.sleep(2)
    s.close()
    print(f"vnc-keys: pressed {len(keys)} keys")


if __name__ == "__main__":
    main()
