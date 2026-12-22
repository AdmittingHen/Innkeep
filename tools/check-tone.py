#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Checks that a 16-bit WAV file holds a tone near FREQ Hz (CI uses it on
what a guest played through the HD Audio device).

    check-tone.py <file.wav> <freq>
"""
import struct
import sys
import wave

path, want = sys.argv[1], float(sys.argv[2])
with wave.open(path) as w:
    rate, ch, n = w.getframerate(), w.getnchannels(), w.getnframes()
    raw = w.readframes(n)
left = struct.unpack("<%dh" % (len(raw) // 2), raw)[::ch]
loud = [i for i, v in enumerate(left) if abs(v) > 2000]
if not loud:
    sys.exit(f"{path}: silent ({len(left)} frames at {rate} Hz)")
a, b = loud[0], loud[-1]
seg = left[a : b + 1]
crossings = sum(1 for x, y in zip(seg, seg[1:]) if (x < 0) != (y < 0))
seconds = len(seg) / rate
freq = crossings / 2 / seconds
peak = max(abs(v) for v in seg)
print(f"{path}: {rate} Hz, {ch} channels, {seconds:.2f} s of sound, ~{freq:.0f} Hz, peak {peak}")
if abs(freq - want) > want * 0.05 or seconds < 0.3:
    sys.exit("not the expected tone")
