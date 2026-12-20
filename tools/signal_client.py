#!/usr/bin/env python3
"""Print the signal feed of `p25 trunk --serve ADDR --signal-debug`.

Usage:
    tools/signal_client.py HOST:PORT [--window 30s|5m|1h] [--inspect HZ]
                           [--count N] [--rows]

Connects to the wire server over TCP, turns call audio off, subscribes to
the signal feed and prints one JSON object per line: the `info`, `table`, `inspect`, `log` and
`refused` events as the server sends them, and each spectrum row as
{"type": "spectrum", "stream_ms": ..., "peak_hz": ..., "peak_dbfs_hz": ...}
(with --rows, its levels in dBFS/Hz too). Call events, audio and
heartbeats are skipped. Exits after N printed lines with --count, else on
Ctrl-C or when the server closes. A developer diagnostic: see
docs/TUNING.md. Standard library only.
"""

import argparse
import json
import socket
import struct
import sys

# Frame layout (crates/wire/src/frame.rs): a big-endian u32 length that
# counts the kind byte and the payload, the kind byte, the payload.
LENGTH_PREFIX = struct.Struct(">I")
KIND_COMMAND = 4
KIND_SIGNAL_EVENT = 6
KIND_SIGNAL_DATA = 7
# Signal data (crates/wire/src/signal.rs): a subtype byte, a big-endian
# u64 stream time in milliseconds, then the levels.
SIGNAL_DATA_HEADER = struct.Struct(">BQ")
SIGNAL_DATA_SPECTRUM = 1
WINDOWS = ("30s", "5m", "1h")


def encode_frame(kind, payload):
    """One frame of `kind` carrying `payload` (bytes)."""
    return LENGTH_PREFIX.pack(len(payload) + 1) + bytes([kind]) + payload


def no_audio_command():
    """The `subscribe` command frame for no call's audio: the feed is all
    this client reads."""
    command = {"type": "subscribe", "targets": []}
    return encode_frame(KIND_COMMAND, json.dumps(command).encode())


def subscribe_command(window, inspect_hz=None):
    """The `signal_subscribe` command frame."""
    command = {"type": "signal_subscribe", "window": window}
    if inspect_hz is not None:
        command["inspect_hz"] = inspect_hz
    return encode_frame(KIND_COMMAND, json.dumps(command).encode())


def split_frames(buffer):
    """The complete frames at the start of `buffer` as (kind, payload)
    pairs, and the bytes left over."""
    frames = []
    offset = 0
    while len(buffer) - offset >= LENGTH_PREFIX.size:
        (length,) = LENGTH_PREFIX.unpack_from(buffer, offset)
        if length == 0:
            raise ValueError("a frame of length 0")
        end = offset + LENGTH_PREFIX.size + length
        if end > len(buffer):
            break
        start = offset + LENGTH_PREFIX.size
        frames.append((buffer[start], bytes(buffer[start + 1:end])))
        offset = end
    return frames, bytes(buffer[offset:])


def decode_spectrum(payload):
    """A spectrum row's (stream_ms, levels), or None for another subtype."""
    if len(payload) < SIGNAL_DATA_HEADER.size:
        raise ValueError(f"signal data of {len(payload)} bytes")
    subtype, stream_ms = SIGNAL_DATA_HEADER.unpack_from(payload)
    if subtype != SIGNAL_DATA_SPECTRUM:
        return None
    return stream_ms, list(payload[SIGNAL_DATA_HEADER.size:])


def spectrum_line(stream_ms, levels, axis, rows=False):
    """A spectrum row as a printable object, read with the `info` axis."""
    line = {"type": "spectrum", "stream_ms": stream_ms}
    if axis is None or not levels:
        line["levels"] = levels
        return line

    def dbfs_hz(level):
        return round(axis["min_dbfs_hz"] + axis["step_db"] * level, 1)

    peak = max(range(len(levels)), key=levels.__getitem__)
    line["peak_hz"] = axis["first_hz"] + (peak + 0.5) * axis["column_hz"]
    line["peak_dbfs_hz"] = dbfs_hz(levels[peak])
    if rows:
        line["levels_dbfs_hz"] = [dbfs_hz(level) for level in levels]
    return line


def lines(frames, state, rows=False):
    """The printable objects of `frames`; `state` keeps the axis."""
    for kind, payload in frames:
        if kind == KIND_SIGNAL_EVENT:
            event = json.loads(payload)
            if event.get("type") == "info":
                state["axis"] = event.get("spectrum")
            yield event
        elif kind == KIND_SIGNAL_DATA:
            row = decode_spectrum(payload)
            if row is not None:
                yield spectrum_line(*row, state.get("axis"), rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("address", help="the --serve HOST:PORT")
    parser.add_argument("--window", choices=WINDOWS, default="30s")
    parser.add_argument("--inspect", type=int, metavar="HZ", help="channel to inspect")
    parser.add_argument("--count", type=int, help="exit after this many lines")
    parser.add_argument("--rows", action="store_true", help="print every spectrum level")
    args = parser.parse_args()
    host, _, port = args.address.rpartition(":")
    state = {}
    printed = 0
    with socket.create_connection((host or "127.0.0.1", int(port))) as connection:
        connection.sendall(no_audio_command() + subscribe_command(args.window, args.inspect))
        buffer = b""
        while True:
            chunk = connection.recv(65536)
            if not chunk:
                return 0
            frames, buffer = split_frames(buffer + chunk)
            for line in lines(frames, state, args.rows):
                print(json.dumps(line), flush=True)
                printed += 1
                if args.count is not None and printed >= args.count:
                    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
