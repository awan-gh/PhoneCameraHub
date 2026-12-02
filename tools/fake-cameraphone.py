#!/usr/bin/env python3
"""Stand-in for an Android phone running CameraPhone, for testing the hub
without a device. Speaks the phone side of that app's HTTP + packet
protocol on 127.0.0.1:4748: GET /v1/capabilities, GET /v1/stream (16-byte
"CP" packets from an Annex B fixture, looped), PATCH /v1/control (printed),
and answers the UDP discovery probe on 4749.

    python tools/fake-cameraphone.py [--fixture tools/testdata/android-1080p.h264] [--pin 123456]
"""

import argparse
import json
import socket
import struct
import threading
import time
from pathlib import Path

HERE = Path(__file__).parent


def split_access_units(data):
    starts, i = [], 0
    while (idx := data.find(b"\x00\x00\x01", i)) >= 0:
        start = idx - 1 if idx > 0 and data[idx - 1] == 0 else idx
        starts.append((start, idx + 3))
        i = idx + 3
    aus, pending = [], b""
    for n, (s, p) in enumerate(starts):
        end = starts[n + 1][0] if n + 1 < len(starts) else len(data)
        pending += data[s:end]
        if data[p] & 0x1F in (1, 5):
            aus.append((pending, data[p] & 0x1F == 5))
            pending = b""
    return aus


def header(stream_type, flags, pts_us, size):
    return struct.pack(">HBBQI", 0x4350, 1, stream_type, pts_us, ((flags & 0xFF) << 24) | size)


CAPS = {
    "deviceModel": "Fake Pixel 8",
    "soc": "test",
    "codecs": ["h264", "hevc"],
    "hdrCapabilities": [],
    "lenses": [
        {"id": "0", "facing": "back", "focalLength35mmEq": 24, "label": "Main", "oisAvailable": True,
         "isoMin": 50, "isoMax": 3200, "expMinNs": 100000, "expMaxNs": 100000000, "maxZoom": 8.0,
         "resolutions": [{"width": 1920, "height": 1080, "fps": [30, 60]}, {"width": 1280, "height": 720, "fps": [30]}]},
        {"id": "1", "facing": "front", "focalLength35mmEq": 22, "label": "Front", "oisAvailable": False,
         "isoMin": 50, "isoMax": 1600, "expMinNs": 100000, "expMaxNs": 66000000, "maxZoom": 4.0,
         "resolutions": [{"width": 1920, "height": 1080, "fps": [30]}]},
    ],
}


def reply(conn, code, body):
    b = json.dumps(body).encode()
    conn.sendall(f"HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {len(b)}\r\nConnection: close\r\n\r\n".encode() + b)


def handle(conn, args, aus):
    f = conn.makefile("rb")
    line = f.readline().decode().strip()
    hdrs = {}
    while (h := f.readline().decode()) not in ("\r\n", "\n", ""):
        k, _, v = h.partition(":")
        hdrs[k.strip().lower()] = v.strip()
    method, path, *_ = line.split(" ")
    token = hdrs.get("authorization", "").removeprefix("Bearer ")
    ok = token == args.pin if args.pin else token in ("usb-zero-config",)
    if not ok:
        print(f"{method} {path} -> 401 (token {token!r})")
        return reply(conn, 401, {"error": "invalid_pin"})
    body = f.read(int(hdrs.get("content-length", "0") or 0)).decode()
    if path == "/v1/capabilities":
        return reply(conn, 200, CAPS)
    if method == "PATCH" and path == "/v1/control":
        print(f"CONTROL {body}")
        return reply(conn, 200, {"status": "applied"})
    if path.startswith("/v1/stream"):
        print(f"STREAM {path}")
        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-camphone-stream\r\nConnection: keep-alive\r\n\r\n")
        t0 = time.monotonic()
        n = 0
        cfg = aus[0][0].split(b"\x00\x00\x00\x01\x65")[0]
        conn.sendall(header(1, 2, 0, len(cfg)) + cfg)
        while True:
            au, key = aus[n % len(aus)]
            conn.sendall(header(1, 1 if key else 0, int(n * 1e6 / args.fps), len(au)) + au)
            n += 1
            time.sleep(max(0, t0 + n / args.fps - time.monotonic()))
    reply(conn, 404, {"error": "not_found"})


def serve(conn, args, aus):
    try:
        handle(conn, args, aus)
    except OSError as e:
        print(f"connection ended: {e}")
    finally:
        conn.close()


def beacon(args):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("0.0.0.0", 4749))
    while True:
        msg, addr = s.recvfrom(256)
        if msg.startswith(b"CAMPHONE_DISCOVER_V1"):
            tok = "PIN_REQUIRED" if args.pin else "usb-zero-config"
            s.sendto(f"CAMPHONE_HERE_V1|{args.port}|{tok}|Fake Pixel 8".encode(), addr)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=4748)
    ap.add_argument("--fixture", type=Path, default=HERE / "testdata" / "android-1080p.h264")
    ap.add_argument("--fps", type=int, default=30)
    ap.add_argument("--pin", default="")
    args = ap.parse_args()
    aus = split_access_units(args.fixture.read_bytes())
    print(f"{len(aus)} access units; listening on 0.0.0.0:{args.port}")
    threading.Thread(target=beacon, args=(args,), daemon=True).start()
    ls = socket.socket()
    ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    ls.bind(("0.0.0.0", args.port))
    ls.listen(4)
    while True:
        c, _ = ls.accept()
        threading.Thread(target=serve, args=(c, args, aus), daemon=True).start()


if __name__ == "__main__":
    main()
