#!/usr/bin/env python3
"""Turn a trunker decode (a tools/decode.py cache entry of `p25 trunk
--json-output --quality` or `p25 cc --quality`) into the benchmark's
normalised JSONL (#160; the format is in normalized.py).

trunker prints neither raw TSBK octets nor times, so:

TSBKs keep trunker's decoded fields ({"mfid", "opcode", "last_block",
"fields"}); normalized.tsbk_key compares them with other decoders' octets.

Times come from the system's own clock. SYNC_BCST carries the system time
to the microslot (7.5 ms, TIA-102.AABC-E §6.2.33) about 1.5 times a second,
and the control channel sends TSBKs at a nearly steady rate. Each TSBK's
system time is interpolated by its count between the SYNC_BCSTs around it,
and every other line by its position between the TSBKs around it (the
decode prints in sample order, voice channels before the control channel
within one channelizer block of a few ms). t = 0 is the first TSBK. The
scoreboard then puts every decoder on this clock through the SYNC_BCSTs
they all decode. Measured against SDRTrunk's sample-position times this is
good to tens of milliseconds (docs/BENCHMARK.md).

Voice: trunker prints one line per IMBE frame, and an LDU's link control
(LDU1) or encryption sync (LDU2) line right after its seventh frame, where
the last extra piece ends (TIA-102.BAAA-B). Each frequency's frames are one
stream, cut only where a transmission ends: at a voice header, or after
FRAME_GAP_S with no frame. Call boundaries do not cut it, because trunker
can close one call and open the next in the middle of an LDU (a re-grant of
the same talkgroup). Within a stream the markers fix the LDU boundaries:
the seven frames before a marker start its LDU, and up to two after it end
it. Frames no marker accounts for (an LDU whose LC or ES did not decode, or
one cut short) are grouped in nines and typed null. A link control with
fewer than seven frames before it, or with no frame after it in its stream,
is a terminator's (TDULC), not an LDU's. An LDU's t is its last frame's.

Calls: one per call_quality line, from the call's first voice frame or
header on that frequency to its last voice frame.

Python 3 standard library only.
"""

import argparse
import bisect
import collections
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import normalized  # noqa: E402

# Frames of an LDU, and the frame after which its LC or ES arrives.
FRAMES_PER_LDU = 9
FRAMES_BEFORE_EXTRA = 7
# The line that follows an LDU's seventh frame, by the LDU it marks.
MARKERS = {"link_control": "LDU1", "crypto_control": "LDU2"}
VOICE_TYPES = ("voice_frame", "voice_header", "link_control", "crypto_control", "call_quality")
# No frame on a frequency for this long ends its stream: five 20 ms frame
# times, well above the frame spacing and its timestamp jitter.
FRAME_GAP_S = 0.1


def is_tsbk(line):
    return "type" not in line and "opcode" in line


def tsbk_times(parts):
    """System seconds of each TSBK, by count between SYNC_BCST anchors.

    Before the first and after the last anchor the mean TSBK period
    extrapolates. None if there are fewer than two anchors."""
    anchors = [(i, s) for i, s in enumerate(normalized.sync_seconds(p) for p in parts) if s is not None]
    if len(anchors) < 2:
        return None
    (i0, s0), (i1, s1) = anchors[0], anchors[-1]
    period = (s1 - s0) / (i1 - i0) if i1 > i0 else 0.0
    counts = [i for i, _ in anchors]
    times = []
    for i in range(len(parts)):
        k = bisect.bisect_right(counts, i)
        if k == 0:
            times.append(s0 + (i - i0) * period)
        elif k == len(anchors):
            times.append(s1 + (i - i1) * period)
        else:
            (ia, sa), (ib, sb) = anchors[k - 1], anchors[k]
            times.append(sa + (sb - sa) * (i - ia) / (ib - ia))
    return times


def is_patch(line):
    """A patch event line (#174). It carries no TSBK, voice or call, so
    it is dropped before timing: line_times places lines by their output
    position, and a patch line would shift the voice lines around it."""
    return str(line.get("type", "")).startswith("patch_")


def line_times(lines):
    """Seconds from the first TSBK for every line, or None without a clock."""
    tsbk_lines = [n for n, line in enumerate(lines) if is_tsbk(line)]
    parts = [normalized.tsbk_from_trunker(lines[n]) for n in tsbk_lines]
    system = tsbk_times(parts)
    if system is None:
        return None
    zero = system[0]
    out = []
    for n in range(len(lines)):
        k = bisect.bisect_left(tsbk_lines, n)
        if k < len(tsbk_lines) and tsbk_lines[k] == n:
            out.append(system[k] - zero)
        elif k == 0:
            out.append(0.0)
        elif k == len(tsbk_lines):
            out.append(system[-1] - zero)
        else:
            na, nb = tsbk_lines[k - 1], tsbk_lines[k]
            out.append(system[k - 1] - zero + (system[k] - system[k - 1]) * (n - na) / (nb - na))
    return out


def hz(megahertz):
    return int(round(megahertz * 1e6))


def ldu_groups(events):
    """Split one stream's frames into LDUs.

    `events` are ("frame", t, errors) and ("marker", "LDU1"|"LDU2") in
    output order. Returns [(frame type or None, [(t, errors)])]."""
    groups, open_ldu, after = [], None, []
    # Markers after the last frame belong to the terminator, not to an LDU.
    while events and events[-1][0] == "marker":
        events = events[:-1]

    def untyped(frames):
        groups.extend((None, frames[i:i + FRAMES_PER_LDU]) for i in range(0, len(frames), FRAMES_PER_LDU))

    def close(frames):
        """End the open LDU with up to two of `frames`; the rest are untyped."""
        nonlocal open_ldu
        tail = FRAMES_PER_LDU - FRAMES_BEFORE_EXTRA
        if open_ldu is not None:
            open_ldu[1].extend(frames[:tail])
            groups.append(open_ldu)
            frames = frames[tail:]
        open_ldu = None
        untyped(frames)

    for event in events:
        if event[0] == "frame":
            after.append(event[1:])
        elif len(after) >= FRAMES_BEFORE_EXTRA:
            close(after[:-FRAMES_BEFORE_EXTRA])
            open_ldu = (event[1], after[-FRAMES_BEFORE_EXTRA:])
            after = []
    close(after)
    return groups


def voice_records(freq_hz, events):
    out = []
    for frame, frames in ldu_groups(events):
        errors = [e for _, e in frames]
        out.append({"kind": "voice", "t": round(frames[-1][0], 4), "freq_hz": freq_hz, "frame": frame,
                    "imbe_errors": errors if len(errors) == FRAMES_PER_LDU else None})
    return out


def voice_and_calls(lines, times):
    """The voice and call records of a decode's lines."""
    out = []
    streams = collections.defaultdict(list)   # frequency -> its stream's frames and markers
    last_frame = {}                           # frequency -> time of its last frame
    starts = {}                               # frequency -> this call's first voice time

    def end_stream(freq):
        out.extend(voice_records(freq, streams.pop(freq, [])))

    for line, t in zip(lines, times):
        kind = line.get("type")
        if kind not in VOICE_TYPES:
            continue
        freq = hz(line["frequency"])
        if kind == "voice_header":
            end_stream(freq)
        if kind in ("voice_frame", "voice_header"):
            starts.setdefault(freq, t)
        if kind == "voice_frame":
            if t - last_frame.get(freq, t) > FRAME_GAP_S:
                end_stream(freq)
            last_frame[freq] = t
            streams[freq].append(("frame", t, line["errors"]))
        elif kind in MARKERS:
            streams[freq].append(("marker", MARKERS[kind]))
        elif kind == "call_quality":
            start = starts.pop(freq, None)
            if start is not None:
                end = last_frame[freq] if last_frame.get(freq, -1.0) >= start else t
                out.append({"kind": "call", "start": round(start, 4), "end": round(end, 4), "freq_hz": freq,
                            "talkgroup": line.get("talkgroup"), "source": line.get("source"),
                            "encrypted": line.get("encrypted")})
    for freq in sorted(streams):
        end_stream(freq)
    return out


def run_line(meta, version=None):
    sha = (meta.get("binary_sha256") or "")[:12]
    label = version or meta.get("binary_version") or os.path.basename(meta.get("binary", "p25"))
    return {"kind": "run", "decoder": "trunker", "version": f"{label} (sha256 {sha})",
            "config": "p25 " + " ".join(meta.get("args", [])),
            "cpu_user_s": meta.get("user_cpu_seconds"), "cpu_sys_s": meta.get("system_cpu_seconds"),
            "wall_s": meta.get("wall_seconds"), "max_rss_kb": meta.get("max_rss_kb"),
            "clock": "broadcast",
            "timestamps": "SYNC_BCST system time, interpolated by TSBK count and output order; "
                          "t = 0 at the first TSBK"}


def normalize(entry, version=None):
    with open(os.path.join(entry, "meta.json")) as f:
        meta = json.load(f)
    lines = [line for line in normalized.read_jsonl(os.path.join(entry, "stdout.jsonl"))
             if not is_patch(line)]
    times = line_times(lines)
    if times is None:
        raise SystemExit(f"{entry}: fewer than two SYNC_BCST, so no clock")
    records = []
    for line, t in zip(lines, times):
        if is_tsbk(line):
            mfid, opcode, last, fields = normalized.tsbk_from_trunker(line)
            records.append({"kind": "tsbk", "t": round(t, 4), "mfid": mfid, "opcode": opcode,
                            "last_block": last, "name": line.get("name"), "fields": fields})
    records += voice_and_calls(lines, times)
    records.sort(key=lambda r: r.get("t", r.get("start")))
    return [run_line(meta, version)] + records


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--entry", required=True, help="tools/decode.py cache entry directory")
    p.add_argument("--out", required=True, help="normalised JSONL to write")
    p.add_argument("--version", help="label for the binary, e.g. 'main 808a962' (default: its --version)")
    args = p.parse_args(argv)
    objects = normalize(args.entry, args.version)
    normalized.write_jsonl(args.out, objects)
    counts = collections.Counter(obj["kind"] for obj in objects[1:])
    print(json.dumps({"out": args.out, **counts}, sort_keys=True))


if __name__ == "__main__":
    main()
