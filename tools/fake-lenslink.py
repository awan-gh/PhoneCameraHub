#!/usr/bin/env python3
"""Minimal stand-in iPhone running LensLink (camera kind), H.264 or HEVC.
LensLink's own tools/fake-phone.py only does H.264; real iPhones default to
HEVC. Listens on 127.0.0.1:9979, sends HELLO, VIDEO_CONFIG, a STATE with
lenses, then the fixture's access units looped; prints CONTROL commands.

    python tools/fake-lenslink.py --hevc --fixture tools/testdata/iphone-hevc.h265 --fps 60
"""

import argparse
import json
import socket
import struct
import threading
import time
from pathlib import Path


def nal_info(data, p, hevc):
    if hevc:
        t = (data[p] >> 1) & 0x3F
        return t < 32, 16 <= t <= 23
    t = data[p] & 0x1F
    return t in (1, 5), t == 5


def split(data, hevc):
    starts, i = [], 0
    while (idx := data.find(b"\x00\x00\x01", i)) >= 0:
        starts.append((idx - 1 if idx and data[idx - 1] == 0 else idx, idx + 3))
        i = idx + 3
    aus, cur, cur_vcl, key = [], b"", False, False
    for n, (s, p) in enumerate(starts):
        end = starts[n + 1][0] if n + 1 < len(starts) else len(data)
        vcl, irap = nal_info(data, p, hevc)
        # A picture starts at a non-VCL NAL after slices, or at a first slice.
        first_slice = vcl and (not hevc or data[p + 2] & 0x80)
        if cur_vcl and (not vcl or first_slice):
            aus.append((cur, key))
            cur, cur_vcl, key = b"", False, False
        cur += data[s:end]
        cur_vcl = cur_vcl or vcl
        key = key or irap
    if cur:
        aus.append((cur, key))
    return aus


def pkt(ty, payload=b"", flags=0, pts=0):
    return b"OBSC" + struct.pack(">BBHQI", 1, ty, flags, pts, len(payload)) + payload


STATE = {
    "zoom": 1.0, "maxZoom": 10, "exposureBias": 0.0, "focusMode": "auto", "lensPosition": 0.5,
    "flashlight": False, "hasFlashlight": True, "lens": "Main (Wide)",
    "lenses": ["Ultra Wide (0.5×)", "Main (Wide)", "Front"], "resolution": "1080p", "fps": 60,
    "codec": "hevc", "resolutions": ["720p", "1080p", "4K"], "frameRates": [30, 60], "codecs": ["h264", "hevc"],
    "quality": "balanced", "stabilization": "standard", "supportsManualExposure": True,
    "minISO": 32, "maxISO": 3200, "iso": 100, "shutterSeconds": 0.0166, "minShutterSeconds": 0.0001,
    "maxShutterSeconds": 0.0166, "isoMode": "auto", "shutterMode": "auto", "supportsWhiteBalanceLock": True,
    "whiteBalanceMode": "auto", "whiteBalanceTemperature": 5200,
}


def serve(conn, args, aus):
    conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    conn.sendall(pkt(1, json.dumps({"name": args.name, "app": "LensLink", "protocol": 1, "kind": "camera"}).encode()))
    codec = "hevc" if args.hevc else "h264"
    conn.sendall(pkt(2, json.dumps({"codec": codec, "width": 1920, "height": 1080, "fps": args.fps, "kind": "camera"}).encode()))
    conn.sendall(pkt(8, json.dumps(dict(STATE, codec=codec, fps=args.fps)).encode()))

    def reader():
        hdr = b""
        try:
            while True:
                h = conn.recv(20, socket.MSG_WAITALL)
                if len(h) < 20:
                    return
                n = struct.unpack(">I", h[16:20])[0]
                body = conn.recv(n, socket.MSG_WAITALL) if n else b""
                if h[5] == 7:
                    print("CONTROL", body.decode())
        except OSError:
            pass

    threading.Thread(target=reader, daemon=True).start()
    t0, n = time.monotonic(), 0
    while True:
        au, key = aus[n % len(aus)]
        conn.sendall(pkt(3, au, 1 if key else 0, time.monotonic_ns()))
        if n % (2 * args.fps) == 0:
            conn.sendall(pkt(4))
        n += 1
        time.sleep(max(0, t0 + n / args.fps - time.monotonic()))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--fixture", type=Path, required=True)
    ap.add_argument("--hevc", action="store_true")
    ap.add_argument("--fps", type=int, default=30)
    ap.add_argument("--name", default="Fake iPhone (HEVC)")
    ap.add_argument("--port", type=int, default=9979)
    args = ap.parse_args()
    aus = split(args.fixture.read_bytes(), args.hevc)
    print(f"{len(aus)} access units, {sum(k for _, k in aus)} keyframes")
    ls = socket.socket()
    ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    ls.bind(("127.0.0.1", args.port))
    ls.listen(1)
    while True:
        c, _ = ls.accept()
        try:
            serve(c, args, aus)
        except OSError as e:
            print("ended:", e)


if __name__ == "__main__":
    main()
