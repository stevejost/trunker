#!/usr/bin/env python3
"""Head-to-head benchmark harness for SDRTrunk (issue #160).

Python 3 standard library only. Clean room: this script never imports SDRTrunk
code and contains none of it. It writes SDRTrunk's own config files (a tuner
configuration JSON and a playlist XML), runs SDRTrunk as a separate process,
and parses the JSON-lines tap file that process writes.

The process it runs is the SDRTrunk 1.1.0 release JRE plus a small Java
launcher, BenchTap (see --glue). BenchTap links against SDRTrunk (GPL), so it
lives outside the trunker repository and must stay there. It is needed because
SDRTrunk forces every recording tuner to "disabled" at startup and only its GUI
can enable one; BenchTap enables it, starts the control channel, and taps the
decoded messages and call events.

What is kept (CLAUDE.md, competitor outputs): BenchTap writes only the
control channel's TSBKs (octets), the traffic channels' voice LDUs (IMBE
error counts) and voice call events (type, times, frequency, talkgroup and
source), plus replay anchors; normalize reads only those. The playlist sets
ignore_data_calls, so SDRTrunk never follows a data channel, and turns
SDRTrunk's own event logs off. The per-run home is deleted after the run.

Subcommands:
  calibrate  one-off: let SDRTrunk run its vector calibration into a base home
  run        decode one recording with one of CONFIGS; writes
             <out>/<name>.tap.jsonl, .meta.json and .time (and SDRTrunk's
             own log, .stdout.log, only if the run failed)
  normalize  turn a tap file into the benchmark's normalised JSONL

Input handling:
  * int16 IQ WAV/RF64 (SDRconnect): no conversion. SDRTrunk's playback source
    reads raw little-endian int16 I/Q when the file name follows the SDR#
    ".iq" pattern, so the harness makes a symlink with that name. The WAV
    header bytes play as a few garbage samples; their count is subtracted from
    every timestamp.
  * CF32 (.iq/.cf32): converted to raw int16 I/Q (scale 32767, clipped) in the
    work directory. Delete it afterwards (the run subcommand does, unless
    --keep-input).
"""

import argparse
import array
import bisect
import collections
import json
import os
import re
import shutil
import subprocess
import sys
import time
from concurrent.futures import ProcessPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import normalized  # noqa: E402

SDRTRUNK_JVM_OPTS = [
    "--add-exports=javafx.base/com.sun.javafx.event=ALL-UNNAMED",
    "--add-modules=jdk.incubator.vector",
    "--enable-preview",
    "--sun-misc-unsafe-memory-access=allow",
    "--enable-native-access=javafx.graphics",
    "--enable-native-access=ALL-UNNAMED",
    "-Djava.awt.headless=true",
]

# Recording-tuner replay pacing: SDRTrunk reads 65536 frames per timer tick.
REPLAY_BUFFER_FRAMES = 65536
BYTES_PER_FRAME = 4  # int16 I + int16 Q

INT16_MAX, INT16_MIN = 32767, -32768

# name -> (modulation, traffic channel pool, channelizer or None for the default).
# "cqpsk" is the benchmark's configuration: SDRTrunk's defaults except the
# modulation, which SRRCS (simulcast) needs; "cqpsk-cconly" is its control
# channel only counterpart of `p25 cc`. The others are the sweep on RUSH1M.
CONFIGS = {
    "cqpsk": ("CQPSK", 20, None),
    "cqpsk-cconly": ("CQPSK", 0, None),
    "c4fm": ("C4FM", 20, None),
    "cqpsk-het": ("CQPSK", 20, "HETERODYNE"),
    "cqpsk-fc": ("CQPSK", 20, "FAST_CONVOLUTION"),
}

VOICE_CALL_TYPES = {
    "CALL", "CALL_ENCRYPTED", "CALL_GROUP", "CALL_GROUP_ENCRYPTED", "CALL_PATCH_GROUP",
    "CALL_PATCH_GROUP_ENCRYPTED", "CALL_UNIT_TO_UNIT", "CALL_UNIT_TO_UNIT_ENCRYPTED",
    "CALL_INTERCONNECT", "CALL_INTERCONNECT_ENCRYPTED",
}


# ----------------------------------------------------------------------------
# Input preparation
# ----------------------------------------------------------------------------

def _convert_chunk(args):
    src, dst, float_offset, count = args
    with open(src, "rb") as f:
        f.seek(float_offset * 4)
        floats = array.array("f")
        floats.frombytes(f.read(count * 4))
    values = [round(x * INT16_MAX) for x in floats]
    clipped = sum(1 for v in values if not INT16_MIN <= v <= INT16_MAX)
    out = array.array("h", (max(INT16_MIN, min(INT16_MAX, v)) for v in values))
    fd = os.open(dst, os.O_WRONLY)
    try:
        os.pwrite(fd, out.tobytes(), float_offset * 2)
    finally:
        os.close(fd)
    return clipped


def convert_cf32_to_int16(src, dst, workers):
    """CF32 interleaved I/Q -> int16 interleaved I/Q, scale 32767. Returns clipped count."""
    total_floats = os.path.getsize(src) // 4
    with open(dst, "wb") as f:
        f.truncate(total_floats * 2)
    step = 1024 * 1024  # floats per job (even, so I/Q pairs stay together)
    jobs = [(src, dst, off, min(step, total_floats - off)) for off in range(0, total_floats, step)]
    with ProcessPoolExecutor(max_workers=workers) as pool:
        return sum(pool.map(_convert_chunk, jobs))


def sdrsharp_name(center_hz, rate):
    """File name SDRTrunk parses as an SDR# raw int16 recording (rate and centre from the name)."""
    stamp = "20000101-000000"
    rate_txt = f"{rate}Sps"
    return f"{stamp}_bench_{center_hz}Hz_{rate_txt}.iq"


def prepare_input(recording, center_hz, rate, workdir, workers):
    """Return (path SDRTrunk should play, garbage frames at start, converted temp file or None, info)."""
    os.makedirs(workdir, exist_ok=True)
    name = os.path.join(workdir, sdrsharp_name(center_hz, rate))
    if os.path.lexists(name):
        os.unlink(name)
    wav = normalized.wav_layout(recording)
    if wav:
        offset, _, wav_rate, channels, bits = wav
        if channels != 2 or bits != 16:
            raise ValueError(f"{recording}: need 2-channel int16 WAV, got {channels} ch {bits} bit")
        if wav_rate != rate:
            raise ValueError(f"{recording}: WAV rate {wav_rate} != --rate {rate}")
        if offset % BYTES_PER_FRAME:
            raise ValueError(f"{recording}: data offset {offset} not frame aligned")
        os.symlink(os.path.abspath(recording), name)
        return name, offset // BYTES_PER_FRAME, None, {"input": "symlink to int16 WAV", "header_frames": offset // 4}
    t0 = time.time()
    try:
        clipped = convert_cf32_to_int16(recording, name, workers)
    except BaseException:
        os.unlink(name)  # never leave a multi-GB half-converted file behind
        raise
    return name, 0, name, {"input": "cf32 converted to int16 (x32767)", "clipped": clipped,
                           "convert_s": round(time.time() - t0, 1)}


# ----------------------------------------------------------------------------
# SDRTrunk home directory (config files)
# ----------------------------------------------------------------------------

def tuner_configuration(path, center_hz):
    return {
        "disabledTuners": [],
        "tunerConfigurations": [{
            "type": "recordingTunerConfiguration",
            "uniqueID": "Recording bench",
            "frequency": center_hz,
            "frequencyCorrection": 0.0,
            "autoPPMCorrectionEnabled": False,
            "minimumFrequency": 0,
            "maximumFrequency": 9223372036854775807,
            "path": path,
        }],
    }


def playlist_xml(cc_hz, modulation, pool_size):
    return f"""<playlist xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" version="4">
  <channel system="SRRCS" site="Countywide" name="SRRCS-CC" enabled="false" order="1">
    <alias_list_name>SRRCS</alias_list_name>
    <decode_configuration xsi:type="decodeConfigP25Phase1" modulation="{modulation}" traffic_channel_pool_size="{pool_size}" ignore_data_calls="true" ignore_encrypted_calls="false"/>
    <source_configuration xsi:type="sourceConfigTuner" source_type="TUNER" frequency="{cc_hz}"/>
  </channel>
</playlist>
"""


def set_preference(home, node, key, value):
    """Set a java.util.prefs entry in the per-run home (SDRTrunk keeps its settings there)."""
    path = os.path.join(home, ".java", ".userPrefs", *node.split("/"), "prefs.xml")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    entries = {}
    if os.path.exists(path):
        with open(path) as f:
            for m in re.finditer(r'<entry key="([^"]*)" value="([^"]*)"/>', f.read()):
                entries[m.group(1)] = m.group(2)
    entries[key] = value
    lines = ['<?xml version="1.0" encoding="UTF-8" standalone="no"?>',
             '<!DOCTYPE map SYSTEM "http://java.sun.com/dtd/preferences.dtd">',
             '<map MAP_XML_VERSION="1.0">']
    lines += [f'  <entry key="{k}" value="{v}"/>' for k, v in sorted(entries.items())]
    lines.append("</map>")
    with open(path, "w") as f:
        f.write("\n".join(lines) + "\n")


def make_home(base_home, home, play_path, center_hz, cc_hz, modulation, pool_size, prefs):
    if os.path.exists(home):
        shutil.rmtree(home)
    os.makedirs(home)
    base_prefs = os.path.join(base_home, ".java")
    if os.path.isdir(base_prefs):
        shutil.copytree(base_prefs, os.path.join(home, ".java"))
    root = os.path.join(home, "SDRTrunk")
    os.makedirs(os.path.join(root, "configuration"))
    os.makedirs(os.path.join(root, "playlist"))
    tuner_json = json.dumps(tuner_configuration(play_path, center_hz), indent=2)
    with open(os.path.join(root, "configuration", "tuner_configuration.json"), "w") as f:
        f.write(tuner_json)
    xml = playlist_xml(cc_hz, modulation, pool_size)
    with open(os.path.join(root, "playlist", "default.xml"), "w") as f:
        f.write(xml)
    for node, key, value in prefs:
        set_preference(home, node, key, value)
    return tuner_json, xml


def java_command(sdrtrunk, glue, home, tap_path, drain_ms):
    java = os.path.join(sdrtrunk, "bin", "java")
    cp = os.path.join(glue, "classes") + ":" + os.path.join(sdrtrunk, "lib", "*")
    return [java, *SDRTRUNK_JVM_OPTS, f"-Duser.home={home}", "-cp", cp, "BenchTap", tap_path, str(drain_ms)]


def sdrtrunk_version(sdrtrunk):
    jars = [j for j in os.listdir(os.path.join(sdrtrunk, "lib")) if re.fullmatch(r"sdr-trunk-[\d.]+\.jar", j)]
    return jars[0][len("sdr-trunk-"):-len(".jar")] if jars else "unknown"


# ----------------------------------------------------------------------------
# Subcommands
# ----------------------------------------------------------------------------

def cmd_calibrate(args):
    """Run SDRTrunk headless with an empty playlist until its vector calibration finishes."""
    os.makedirs(args.base_home, exist_ok=True)
    java = os.path.join(args.sdrtrunk, "bin", "java")
    cp = os.path.join(args.sdrtrunk, "lib", "*")
    cmd = [java, *SDRTRUNK_JVM_OPTS, f"-Duser.home={args.base_home}", "-cp", cp, "io.github.dsheirer.gui.SDRTrunk"]
    log_path = os.path.join(args.base_home, "calibrate.log")
    with open(log_path, "w") as log:
        proc = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)
    deadline = time.time() + 900
    state = "starting"
    try:
        while time.time() < deadline and proc.poll() is None:
            time.sleep(2)
            with open(log_path) as f:
                text = f.read()
            if "Calibration Complete" in text:
                state = "calibrated"
                break
            if "starting main application headless" in text and "Calibrating software" not in text:
                state = "already calibrated"
                break
    finally:
        time.sleep(2)
        proc.terminate()
        proc.wait(timeout=30)
    print(f"{state}: {args.base_home}")


def cmd_run(args):
    os.makedirs(args.out, exist_ok=True)
    work = os.path.join(args.work, args.name)
    os.makedirs(work, exist_ok=True)
    play_path, header_frames, temp_input, input_info = prepare_input(
        args.recording, args.center, args.rate, work, args.workers)
    modulation, pool, channelizer = CONFIGS[args.config]
    try:
        home = os.path.join(work, "home")
        prefs = []
        if channelizer:
            prefs.append(("io/github/dsheirer/preference/source", "channelizer.type", channelizer))
        tuner_json, xml = make_home(args.base_home, home, play_path, args.center, args.cc, modulation,
                                    pool, prefs)
        tap = os.path.join(args.out, f"{args.name}.tap.jsonl")
        time_file = os.path.join(args.out, f"{args.name}.time")
        log_file = os.path.join(args.out, f"{args.name}.stdout.log")
        cmd = java_command(args.sdrtrunk, args.glue, home, tap, args.drain_ms)
        full = ["/usr/bin/time", "-v", "-o", time_file, *cmd]
        duration = (os.path.getsize(args.recording) / (8 if temp_input else 4)) / args.rate
        timeout = duration * 1.5 + 180
        t0 = time.time()
        with open(log_file, "w") as log:
            result = subprocess.run(full, stdout=log, stderr=subprocess.STDOUT, timeout=timeout, check=False)
        # SDRTrunk's application log is kept only to debug a failed run.
        if result.returncode == 0:
            os.unlink(log_file)
        meta = {
            "name": args.name, "config": args.config, "recording": os.path.abspath(args.recording),
            "center_hz": args.center,
            "rate": args.rate, "cc_hz": args.cc, "header_frames": header_frames, "input": input_info,
            "version": sdrtrunk_version(args.sdrtrunk), "command": cmd,
            "tuner_configuration.json": tuner_json, "playlist.xml": xml,
            "preferences": prefs, "harness_wall_s": round(time.time() - t0, 1), "returncode": result.returncode,
            "time": normalized.parse_time_v(time_file),
        }
        # The per-run home holds nothing the benchmark keeps: remove it.
        shutil.rmtree(home)
        with open(os.path.join(args.out, f"{args.name}.meta.json"), "w") as f:
            json.dump(meta, f, indent=2)
        print(json.dumps(meta["time"]))
    finally:
        if temp_input and not args.keep_input:
            os.unlink(temp_input)
        elif os.path.islink(play_path):
            os.unlink(play_path)


class Clock:
    """Maps SDRTrunk wall-clock timestamps (ms) to seconds from file start.

    The tap records an anchor per replay buffer: the wall time of the read and
    the frame index just after it. A timestamp maps to the start of the latest
    buffer read at or before it, plus the elapsed milliseconds."""

    def __init__(self, anchors, rate, header_frames):
        self.walls = [a[0] for a in anchors]
        self.locs = [a[1] for a in anchors]
        self.rate = rate
        self.header = header_frames

    def t(self, wall_ms):
        if not self.walls or wall_ms is None or wall_ms <= 0:
            return None
        i = bisect.bisect_right(self.walls, wall_ms) - 1
        if i < 0:
            i = 0
        start_frame = self.locs[i] - REPLAY_BUFFER_FRAMES
        if i > 0:
            start_frame = self.locs[i - 1]
        return round((start_frame - self.header) / self.rate + (wall_ms - self.walls[i]) / 1000.0, 4)


def talkgroup_of(to):
    """Talkgroup number of an event's TO identifier.

    Plain groups print as "3605". Patched groups print as "P:3571 [3565]": the
    granted (super)group first, then the patched members; the granted one is returned."""
    if not to:
        return None
    if to.isdigit():
        return int(to)
    m = re.match(r"P:(\d+)", to)
    return int(m.group(1)) if m else to


def cmd_normalize(args):
    with open(args.meta) as f:
        meta = json.load(f)
    anchors, msgs, events, chans = [], [], {}, []
    with open(args.tap) as f:
        for line in f:
            try:
                rec = json.loads(line)
            except json.JSONDecodeError:
                continue  # a line cut by the forced exit
            k = rec.get("k")
            if k == "anchor":
                anchors.append((rec["w"], rec["loc"]))
            elif k == "msg":
                msgs.append(rec)
            elif k == "event":
                events[rec["id"]] = rec  # keep the last update of each event
            elif k == "chan":
                chans.append(rec)
    clock = Clock(anchors, meta["rate"], meta["header_frames"])
    tm = meta["time"]
    run = {
        "kind": "run", "decoder": "sdrtrunk", "version": "v" + meta["version"],
        "config": json.dumps({
            "command": " ".join(meta["command"]),
            "tuner_configuration.json": meta["tuner_configuration.json"],
            "playlist.xml": meta["playlist.xml"],
            "preferences": meta["preferences"],
            "input": meta["input"],
            "timestamps": "from replay sample position (anchor per 65536-frame buffer, ms resolution)",
        }),
        "cpu_user_s": tm.get("cpu_user_s"), "cpu_sys_s": tm.get("cpu_sys_s"),
        "wall_s": tm.get("wall_s"), "max_rss_kb": tm.get("max_rss_kb"), "clock": "sample",
    }
    # TSBKs and LDUs stay in the order SDRTrunk emitted them: its message
    # times are milliseconds and can run 1 ms backwards across replay buffers.
    tsbks, voice, calls = [], [], []
    for m in msgs:
        t = clock.t(m["w"])
        if "hex" in m:
            if not m["valid"] or m["traffic"]:
                continue
            hexstr = m["hex"]
            if m["bits"] < 80 or len(hexstr) < 20:
                continue
            tsbks.append({"kind": "tsbk", "t": t, "octets": hexstr[:20].lower()})
        elif m.get("cls") in ("LDU1Message", "LDU2Message"):
            if not m["traffic"]:
                continue
            voice.append({"kind": "voice", "t": t, "freq_hz": m["freq"], "frame": m["cls"][:4],
                          "imbe_errors": m.get("imbe")})
    for e in events.values():
        if e["type"] not in VOICE_CALL_TYPES:
            continue
        if not e["freq"]:
            # Provisional event for a grant heard before the channel's identifier update; SDRTrunk
            # replaces it with a new event once the frequency is known.
            continue
        start = clock.t(e["start"])
        end = clock.t(e["end"]) if e["end"] and e["end"] > 0 else clock.t(e["start"] + max(e["dur"], 0))
        tg = talkgroup_of(e["to"])
        src = int(e["from"]) if e["from"] and e["from"].isdigit() else None
        calls.append({"kind": "call", "start": start, "end": end, "freq_hz": e["freq"] or None,
                      "talkgroup": tg, "source": src, "encrypted": "ENCRYPTED" in e["type"]})
    calls.sort(key=lambda c: c["start"] if c["start"] is not None else -1)
    out = [run] + tsbks + voice + calls
    normalized.write_jsonl(args.output, out)
    counts = collections.Counter(obj["kind"] for obj in out[1:])
    print(json.dumps({"output": args.output, "counts": dict(sorted(counts.items())), "anchors": len(anchors),
                      "channels_started": len(chans)}))


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)

    c = sub.add_parser("calibrate")
    c.add_argument("--sdrtrunk", required=True, help="unzipped SDRTrunk release dir (has bin/java, lib/)")
    c.add_argument("--base-home", required=True, help="dir that will hold the calibrated java prefs")
    c.set_defaults(func=cmd_calibrate)

    r = sub.add_parser("run")
    r.add_argument("--sdrtrunk", required=True)
    r.add_argument("--glue", required=True, help="BenchTap dir (contains classes/)")
    r.add_argument("--base-home", required=True)
    r.add_argument("--recording", required=True)
    r.add_argument("--center", type=int, required=True, help="recording centre frequency, Hz")
    r.add_argument("--rate", type=int, required=True, help="sample rate, S/s")
    r.add_argument("--cc", type=int, required=True, help="control channel frequency, Hz")
    r.add_argument("--config", default="cqpsk", choices=list(CONFIGS), help="see CONFIGS")
    r.add_argument("--name", required=True)
    r.add_argument("--out", required=True)
    r.add_argument("--work", required=True)
    r.add_argument("--drain-ms", type=int, default=4000)
    r.add_argument("--workers", type=int, default=8)
    r.add_argument("--keep-input", action="store_true")
    r.set_defaults(func=cmd_run)

    n = sub.add_parser("normalize")
    n.add_argument("--tap", required=True)
    n.add_argument("--meta", required=True)
    n.add_argument("--output", required=True)
    n.set_defaults(func=cmd_normalize)

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
