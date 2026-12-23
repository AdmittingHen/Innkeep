#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Drives a guest's serial console: runs a command, waits for text on its
output and types replies, then checks that the guest powered off.

    console-test.py LOG TIMEOUT EXPECT=REPLY... -- innkeep boot ...

Each EXPECT=REPLY waits (in order) for EXPECT in the console output, then
types REPLY followed by Enter (an empty REPLY types nothing). Everything
the guest prints goes to LOG. Exits 0 when every EXPECT was seen and the
VM exited with status 0.
"""
import os
import re
import subprocess
import sys
import threading
import time


def main():
    sep = sys.argv.index("--")
    log_path, timeout = sys.argv[1], float(sys.argv[2])
    steps = [a.split("=", 1) for a in sys.argv[3:sep]]
    cmd = sys.argv[sep + 1 :]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    seen = bytearray()
    lock = threading.Lock()

    def reader():
        with open(log_path, "wb") as log:
            while True:
                chunk = os.read(proc.stdout.fileno(), 4096)
                if not chunk:
                    return
                log.write(chunk)
                log.flush()
                with lock:
                    seen.extend(chunk)

    def fail(why):
        print(f"console-test: {why}; the console's last lines:", flush=True)
        with lock:
            tail = bytes(seen[-3000:]).decode("utf-8", "replace")
        print(re.sub(r"\x1b\[[0-9;=?]*[A-Za-z]", "", tail).replace("\r", ""), flush=True)
        proc.kill()
        sys.exit(1)

    t = threading.Thread(target=reader, daemon=True)
    t.start()
    deadline = time.time() + timeout
    pos = 0
    for expect, reply in steps:
        print(f"console-test: waiting for {expect!r}", flush=True)
        while True:
            with lock:
                i = seen.find(expect.encode(), pos)
            if i >= 0:
                pos = i + len(expect)
                break
            if time.time() > deadline or proc.poll() is not None:
                fail(f"never saw {expect!r}")
            time.sleep(0.2)
        if reply:
            time.sleep(0.5)
            proc.stdin.write(reply.encode() + b"\r")
            proc.stdin.flush()
    try:
        code = proc.wait(timeout=max(1, deadline - time.time()))
    except subprocess.TimeoutExpired:
        fail("the guest didn't power off")
    t.join(5)
    print(f"console-test: guest exited with {code}", flush=True)
    sys.exit(0 if code == 0 else 1)


if __name__ == "__main__":
    main()
