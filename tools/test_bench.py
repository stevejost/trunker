"""Tests for the head-to-head benchmark in tools/bench (#160).

Run: python3 -m unittest discover -s tools

All unit IDs, talkgroups and log lines here are synthetic; the log lines
copy only the layout of each competitor's output.
"""

import contextlib
import io
import json
import os
import struct
import sys
import tempfile
import unittest

BENCH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "bench")
for sub in ("", "op25", "sdrtrunk", "dsdfme"):
    sys.path.insert(0, os.path.join(BENCH, sub))

import bench_sdrtrunk  # noqa: E402
import dsdfme_bench  # noqa: E402
import normalized  # noqa: E402
import op25_normalize  # noqa: E402
import op25_run  # noqa: E402
import run_bench  # noqa: E402
import scoreboard  # noqa: E402
import trunker_normalize  # noqa: E402

SOURCE = 1001          # synthetic unit IDs
OTHER_SOURCE = 2002
TALKGROUP = 100
CHANNEL = 0x1010       # identifier 1, channel number 16


def crc16(data):
    """TSBK CRC (poly 0x1021, init 0, final XOR 0xFFFF), for building fixtures."""
    crc = 0
    for byte in data:
        crc ^= byte << 8
        for _ in range(8):
            crc = ((crc << 1) ^ 0x1021) & 0xFFFF if crc & 0x8000 else (crc << 1) & 0xFFFF
    return crc ^ 0xFFFF


def tsbk_octets(opcode, mfid, args, last=False):
    """12 TSBK octets: header, 8 argument octets, valid CRC."""
    head = bytes([(0x80 if last else 0) | opcode, mfid]) + bytes(args)
    return head + crc16(head).to_bytes(2, "big")


GRANT_ARGS = [0x04, CHANNEL >> 8, CHANNEL & 0xFF, 0, TALKGROUP, 0, SOURCE >> 8, SOURCE & 0xFF]
GRANT = tsbk_octets(0x00, 0x00, GRANT_ARGS)


def sync_args(minute, microslot):
    """SYNC_BCST arguments for 2026-12-17 18:<minute> plus `microslot`."""
    word = (26 << 33) | (12 << 29) | (17 << 24) | (18 << 19) | (minute << 13) | microslot
    return [0x00, 0x04, 0x2A] + list(word.to_bytes(5, "big"))


def sync_line(minute, microslot, seconds):
    return {"nac": "0x5FC", "opcode": "0x30", "name": "SYNC_BCST", "last_block": True, "manufacturer_id": 0,
            "system_time": "2026-12-17T18:%02d:%06.3f" % (minute, seconds), "microslot": microslot,
            "flags": "0x00042A"}


def trunker_grant(talkgroup=TALKGROUP):
    return {"nac": "0x5FC", "opcode": "0x00", "name": "GRP_V_CH_GRANT", "last_block": False,
            "manufacturer_id": 0, "service_options": 4, "emergency": False, "encrypted": False,
            "duplex": False, "packet": False, "priority": 4, "channel": CHANNEL, "frequency": None,
            "talkgroup": talkgroup, "source": SOURCE}


def frame(megahertz, errors=0):
    return {"type": "voice_frame", "frequency": megahertz, "talkgroup": TALKGROUP, "source": SOURCE,
            "errors": errors}


class TsbkKeyTest(unittest.TestCase):
    def test_octets_and_trunker_fields_give_one_key(self):
        from_octets = normalized.tsbk_key({"octets": GRANT[:10].hex()})
        parts = normalized.tsbk_from_trunker(trunker_grant())
        from_fields = normalized.tsbk_key({"mfid": parts[0], "opcode": parts[1], "last_block": parts[2],
                                           "fields": parts[3]})
        self.assertEqual(from_octets, from_fields)

    def test_a_different_talkgroup_is_a_different_message(self):
        other = tsbk_octets(0x00, 0x00, GRANT_ARGS[:4] + [1] + GRANT_ARGS[5:])
        self.assertNotEqual(normalized.tsbk_key({"octets": GRANT[:10].hex()}),
                            normalized.tsbk_key({"octets": other[:10].hex()}))

    def test_unknown_and_protected_keep_their_argument_octets(self):
        unknown = tsbk_octets(0x0B, 0x90, [0, 0, 0, 0, 0, 0, 1, 0x87])
        self.assertEqual(normalized.tsbk_from_octets(unknown[:10].hex())[3], {"data": "0000000000000187"})
        line = {"opcode": "0x0B", "manufacturer_id": 0x90, "last_block": False, "data": "0000000000000187"}
        self.assertEqual(normalized.tsbk_from_trunker(line)[3], {"data": "0000000000000187"})
        protected = bytes([0x40]) + GRANT[1:10]
        self.assertIn("data", normalized.tsbk_from_octets(protected.hex())[3])

    def test_sync_bcst_matches_trunker_and_gives_system_seconds(self):
        octets = tsbk_octets(0x30, 0x00, sync_args(2, 3230), last=True)
        from_octets = normalized.tsbk_from_octets(octets[:10].hex())
        from_line = normalized.tsbk_from_trunker(sync_line(2, 3230, 24.225))
        self.assertEqual(from_octets, from_line)
        seconds = normalized.sync_seconds(from_octets)
        self.assertAlmostEqual(seconds % 3600, 2 * 60 + 3230 * 0.0075)

    def test_channel_plan_resolves_a_grant(self):
        iden = {"mfid": 0, "opcode": 0x3D, "last_block": False,
                "fields": {"identifier": 1, "transmit_offset": -45_000_000, "channel_spacing": 12_500,
                           "base_frequency": 851_006_250}}
        plan = normalized.channel_plan([iden])
        self.assertEqual(normalized.channel_hz(plan, CHANNEL), 851_006_250 + 16 * 12_500)
        self.assertIsNone(normalized.channel_hz(plan, 0x2010))
        grant = normalized.voice_grant(normalized.tsbk_from_octets(GRANT[:10].hex()))
        self.assertEqual(grant, (CHANNEL, TALKGROUP, SOURCE))


class ImpairedTest(unittest.TestCase):
    def test_clean_stream_is_never_impaired(self):
        flags, rate = normalized.impaired_flags([0] * 9)
        self.assertEqual(flags, [False] * 9)
        self.assertEqual(rate, 0.0)

    def test_ten_corrected_bits_repeat_and_a_high_rate_mutes(self):
        # eR after 12 errors is 0.00438, so the threshold is 10.18.
        self.assertEqual(normalized.impaired_flags([9, 12])[0], [False, True])
        # eR climbs past 0.0875 under a steady 15 errors per frame.
        self.assertTrue(normalized.impaired_flags([15] * 40)[0][-1])


class TrunkerNormalizeTest(unittest.TestCase):
    def test_times_interpolate_between_sync_broadcasts(self):
        lines = [sync_line(2, 0, 0.0), trunker_grant(), frame(851.0), trunker_grant(),
                 sync_line(2, 400, 3.0)]
        self.assertEqual([round(t, 6) for t in trunker_normalize.line_times(lines)], [0, 1, 1.5, 2, 3])

    def test_without_two_sync_broadcasts_there_is_no_clock(self):
        self.assertIsNone(trunker_normalize.line_times([sync_line(2, 0, 0.0), trunker_grant()]))

    def ldus(self, lines):
        times = [float(n) for n in range(len(lines))]
        return trunker_normalize.voice_and_calls(lines, times)

    def test_frames_group_into_typed_ldus_and_a_call(self):
        f = 851.0125
        lines = ([frame(f)] * 7 + [{"type": "link_control", "frequency": f}, frame(f),
                                   {"type": "data_fragment", "frequency": f}, frame(f, 2)]
                 + [frame(f)] * 7 + [{"type": "crypto_control", "frequency": f}] + [frame(f)] * 2
                 + [{"type": "call_quality", "frequency": f, "talkgroup": TALKGROUP, "source": SOURCE,
                     "encrypted": False}])
        out = self.ldus(lines)
        voice = [o for o in out if o["kind"] == "voice"]
        self.assertEqual([v["frame"] for v in voice], ["LDU1", "LDU2"])
        self.assertEqual(voice[0]["imbe_errors"], [0] * 8 + [2])
        self.assertEqual(voice[0]["t"], 10.0)
        call = [o for o in out if o["kind"] == "call"][0]
        self.assertEqual((call["start"], call["end"], call["talkgroup"]), (0.0, 20.0, TALKGROUP))

    def test_markers_fix_ldu_boundaries(self):
        f = 851.0125
        li = {"type": "link_control", "frequency": f}
        es = {"type": "crypto_control", "frequency": f}
        # A cut LDU of three frames, a full LDU1, an LDU whose LC or ES did not
        # decode, an LDU1 cut after its eighth frame, a terminator's LC.
        lines = ([frame(f)] * 3 + [frame(f)] * 7 + [li] + [frame(f)] * 2 + [frame(f)] * 9
                 + [frame(f)] * 7 + [li, frame(f), li])
        voice = [o for o in self.ldus(lines) if o["kind"] == "voice"]
        shapes = [(v["frame"], v["imbe_errors"] is not None) for v in voice]
        self.assertEqual(shapes, [(None, False), ("LDU1", True), (None, True), ("LDU1", False)])
        self.assertEqual(voice[-1]["t"], float(len(lines) - 2))
        self.assertEqual([o for o in self.ldus([frame(f)] * 7 + [es] + [frame(f)] * 2)
                          if o["kind"] == "voice"][0]["frame"], "LDU2")


def run_objects(decoder, tsbks=(), voice=(), calls=(), clock="sample"):
    return [{"kind": "run", "decoder": decoder, "clock": clock, "cpu_user_s": 1.0, "cpu_sys_s": 0.5}] + \
        list(tsbks) + list(voice) + list(calls)


def octet_tsbk(t, octets):
    return {"kind": "tsbk", "t": t, "octets": octets[:10].hex()}


def status(rfss, t):
    return octet_tsbk(t, tsbk_octets(0x3A, 0x00, [0, 0x05, 0xF2, rfss, 12, 0, 1, 0]))


class ControlChannelTest(unittest.TestCase):
    def test_superset_check_and_messages_only_one_decoder_found(self):
        a, b, c, d = (status(n, float(n)) for n in range(1, 5))
        runs = [scoreboard.Run(run_objects("trunker", [a, b, c])),
                scoreboard.Run(run_objects("op25", [a, c, d])),
                scoreboard.Run(run_objects("sdrtrunk", [a, b, dict(d, t=4.2)]))]
        rows = {r["decoder"]: r for r in scoreboard.control(runs, "sdrtrunk")}
        self.assertEqual(rows["op25"]["in_trunker_in_order"], 2)
        self.assertEqual(rows["op25"]["missing_from_trunker"], 1)
        self.assertFalse(rows["op25"]["trunker_superset"])
        self.assertEqual(rows["op25"]["trunker_only_vs_this"], 1)
        # d is in both competitors (0.2 s apart), so in neither's "only" list.
        self.assertEqual(rows["op25"]["only_this_decoder"], 0)
        self.assertEqual(rows["trunker"]["only_this_decoder"], 0)
        self.assertEqual(rows["sdrtrunk"]["time_error_p90_s"], 0)

    def test_examples_leave_out_unit_ids(self):
        run = scoreboard.Run(run_objects("op25", [octet_tsbk(1.0, GRANT)]))
        shown = scoreboard.example(run, 0)
        self.assertEqual(shown["name"], "GRP_V_CH_GRANT")
        self.assertNotIn("source", shown["fields"])
        self.assertEqual(shown["fields"]["talkgroup"], TALKGROUP)

    def test_clocks_align_on_sync_broadcasts(self):
        sync = tsbk_octets(0x30, 0x00, sync_args(2, 400), last=True)
        late = scoreboard.Run(run_objects("op25", [octet_tsbk(5.5, sync)], clock="wall"))
        ref = scoreboard.Run(run_objects("sdrtrunk", [octet_tsbk(5.0, sync)]))
        self.assertEqual(scoreboard.align_clocks([late, ref]), "sdrtrunk")
        self.assertEqual(late.tsbks[0]["t"], 5.0)


IDEN = tsbk_octets(0x3D, 0x00, list(((1 << 60) | (0x7D << 42) | (100 << 32) | 170_201_250)
                                    .to_bytes(8, "big")))
GRANT_HZ = 851_006_250 + 16 * 12_500


def ldu(t, errors=0):
    return {"kind": "voice", "t": t, "freq_hz": GRANT_HZ, "frame": "LDU1", "imbe_errors": [errors] * 9}


class TransmissionTest(unittest.TestCase):
    def runs(self):
        cc = [octet_tsbk(0.5, IDEN), octet_tsbk(10.0, GRANT)]
        return [scoreboard.Run(run_objects("trunker", cc, [ldu(10.6), ldu(10.78)])),
                scoreboard.Run(run_objects("op25", cc, [ldu(10.78)])),
                scoreboard.Run(run_objects("sdrtrunk", cc, [ldu(10.6, errors=12)])),
                scoreboard.Run(run_objects("dsd-fme", cc, [ldu(30.0)]))]

    def test_latency_and_first_ldu_loss(self):
        result = scoreboard.transmissions(self.runs())
        self.assertEqual(result["transmissions"], 1)
        rows = {r["decoder"]: r for r in result["decoders"]}
        self.assertEqual(rows["trunker"]["latency_median_s"], 0.6)
        self.assertEqual(rows["trunker"]["first_ldu_lost_pct"], 0.0)
        self.assertEqual(rows["op25"]["first_ldu_late_pct"], 100.0)       # one LDU after the earliest
        self.assertEqual(rows["sdrtrunk"]["first_ldu_impaired_pct"], 100.0)
        self.assertEqual(rows["dsd-fme"]["captured"], 0)                  # outside the 2 s window
        self.assertEqual(rows["dsd-fme"]["first_ldu_lost_pct"], 100.0)

    def test_a_grant_to_a_busy_channel_is_not_a_new_transmission(self):
        runs = self.runs()
        runs[0].voice.insert(0, ldu(9.8))
        self.assertEqual(scoreboard.transmissions(runs)["grants_on_busy_channel"], 1)


class CallsTest(unittest.TestCase):
    def test_talkgroup_and_source_agreement(self):
        def call(start, talkgroup, source):
            return {"kind": "call", "start": start, "end": start + 3, "freq_hz": GRANT_HZ,
                    "talkgroup": talkgroup, "source": source, "encrypted": False}
        runs = [scoreboard.Run(run_objects("trunker", calls=[call(10, TALKGROUP, SOURCE)])),
                scoreboard.Run(run_objects("op25", calls=[call(10.2, TALKGROUP, SOURCE),
                                                          call(10.2, TALKGROUP + 1, None),
                                                          call(50, TALKGROUP, OTHER_SOURCE)]))]
        row = scoreboard.calls(runs)[1]
        self.assertEqual(row["overlap_trunker_call"], 2)
        self.assertEqual(row["talkgroup_agrees_pct"], 50.0)
        self.assertEqual((row["source_both_known"], row["source_agrees_pct"]), (1, 100.0))


OP25_LINES = """\
12/18/26 14:00:00.000000 [0] set control channel=853.450000
12/18/26 14:00:01.000000 [0] NAC 0x5fc TSBK: op=00 : {grant}
12/18/26 14:00:01.100000 [1] voice update:  tg({tg}), rid(0), freq(851.206250), slot(-), prio(3)
12/18/26 14:00:01.100100 [1] Tuning to frequency 851.206250
12/18/26 14:00:01.200000 [1] NAC 0x5fc TSBK: op=00 : {grant}
12/18/26 14:00:01.700000 [1] NAC 0x5fc LDU1: LCW: ec=0, pb=0, sf=1, lco=0 : 00 00 00 00 00 00 00 00 00
{imbe}12/18/26 14:00:01.800000 [1] lcw(0x00) grp_v_ch_usr: opts: 0x04 ga: {tg} s: 0 sa: {src}
12/18/26 14:00:03.000000 [1] releasing:  tg({tg}), freq(851.206250), slot(-), reason(duid15)
"""
IMBE_LINE = "12/18/26 14:00:01.700100 [1] IMBE (CLEARTEXT) 00 11 22 33 44 55 66 77 88 99 aa errs {e}\n"
TIME_V = """\tUser time (seconds): 2.50
\tSystem time (seconds): 1.25
\tElapsed (wall clock) time (h:mm:ss or m:ss): 1:05.90
\tMaximum resident set size (kbytes): 2048
"""


class Op25Test(unittest.TestCase):
    def test_log_lines_normalise(self):
        grant = " ".join("%02x" % b for b in GRANT)
        imbe = "".join(IMBE_LINE.format(e=e) for e in [0] * 8 + [3])
        text = OP25_LINES.format(grant=grant, tg=TALKGROUP, src=SOURCE, imbe=imbe)
        with tempfile.TemporaryDirectory() as run_dir:
            with open(os.path.join(run_dir, "stderr.log"), "w") as f:
                f.write(text)
            with open(os.path.join(run_dir, "time.txt"), "w") as f:
                f.write(TIME_V)
            start = op25_normalize.wall("12/18/26 14:00:00.000000")
            meta = {"recording": {"duration_s": 10.0}, "first_read_epoch": start, "eof_epoch": start + 10.0,
                    "args": {"app": "multi", "cc_hz": 853_450_000}, "cmd": ["multi_rx.py"], "config_text": ""}
            with open(os.path.join(run_dir, "run_meta.json"), "w") as f:
                json.dump(meta, f)
            objects = op25_normalize.normalize(run_dir, "test")
        run, rest = objects[0], objects[1:]
        self.assertEqual((run["cpu_user_s"], run["cpu_sys_s"], run["wall_s"], run["max_rss_kb"]),
                         (2.5, 1.25, 65.9, 2048))
        tsbks = [o for o in rest if o["kind"] == "tsbk"]
        self.assertEqual([o["octets"] for o in tsbks], [GRANT[:10].hex()])   # the CC receiver's only
        voice = [o for o in rest if o["kind"] == "voice"]
        self.assertEqual((voice[0]["freq_hz"], voice[0]["imbe_errors"][-1]), (851_206_250, 3))
        call = [o for o in rest if o["kind"] == "call"][0]
        self.assertEqual((call["talkgroup"], call["source"], call["encrypted"]), (TALKGROUP, SOURCE, False))

    def test_only_the_lines_the_normaliser_reads_are_kept(self):
        self.assertTrue(op25_run.KEPT_LINES.search(b"[1] IMBE (CLEARTEXT) 00 errs 0"))
        self.assertIsNone(op25_run.KEPT_LINES.search(b"[0] something else entirely"))


class SdrtrunkTest(unittest.TestCase):
    def test_tap_normalises(self):
        rate, header = 65536, 20   # one replay buffer per second
        tap = [
            {"k": "anchor", "w": 1000, "loc": 65536 + header},
            {"k": "anchor", "w": 2000, "loc": 2 * 65536 + header},
            {"k": "msg", "w": 2500, "freq": 853_450_000, "traffic": False, "cls": "GroupVoiceChannelGrant",
             "valid": True, "bits": 96, "hex": GRANT.hex().upper()},
            {"k": "msg", "w": 1600, "freq": 853_450_000, "traffic": False, "cls": "X", "valid": False,
             "bits": 96, "hex": GRANT.hex().upper()},
            {"k": "msg", "w": 1700, "freq": GRANT_HZ, "traffic": True, "cls": "LDU2Message", "valid": True,
             "imbe": [0] * 9},
            {"k": "event", "id": 1, "type": "CALL_PATCH_GROUP", "start": 1500, "end": 1900, "dur": 400,
             "freq": GRANT_HZ, "to": f"P:{TALKGROUP} [7]", "from": str(SOURCE)},
            {"k": "event", "id": 2, "type": "DATA_CALL", "start": 1500, "end": 1900, "dur": 400,
             "freq": GRANT_HZ, "to": "7", "from": "8"},
        ]
        meta = {"rate": rate, "header_frames": header, "version": "1.1.0", "command": ["java"],
                "tuner_configuration.json": "{}", "playlist.xml": "", "preferences": [], "input": {},
                "time": {"cpu_user_s": 1.0, "cpu_sys_s": 0.5, "wall_s": 2.0, "max_rss_kb": 1}}
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "tap.jsonl"), "w") as f:
                f.write("".join(json.dumps(o) + "\n" for o in tap) + '{"k": "cut')
            with open(os.path.join(d, "meta.json"), "w") as f:
                json.dump(meta, f)
            out = os.path.join(d, "out.jsonl")
            args = type("Args", (), {"tap": os.path.join(d, "tap.jsonl"), "meta": os.path.join(d, "meta.json"),
                                     "output": out})
            with contextlib.redirect_stdout(io.StringIO()):
                bench_sdrtrunk.cmd_normalize(args)
            objects = normalized.read_jsonl(out)
        kinds = [o["kind"] for o in objects]
        self.assertEqual(kinds, ["run", "call", "voice", "tsbk"])   # invalid and data events dropped
        self.assertEqual((objects[1]["talkgroup"], objects[1]["source"], objects[1]["start"]),
                         (TALKGROUP, SOURCE, 0.5))
        self.assertEqual(objects[2]["t"], 0.7)
        # The second buffer starts one second in (after the header); 0.5 s into it.
        self.assertEqual((objects[3]["octets"], objects[3]["t"]), (GRANT[:10].hex(), 1.5))


class DsdfmeTest(unittest.TestCase):
    def write_run(self, d, lines):
        label = "x"
        with open(os.path.join(d, label + ".err.tsv"), "w") as f:
            for n, text in enumerate(lines):
                f.write(f"{100.0 + n * 0.1:.6f}\t{text}\n")
        with open(os.path.join(d, label + ".replay.log"), "w") as f:
            f.write("L 99.0 listening 1\nT 100.0 0\nT 110.0 10000\nE 110.0 10000\n")
        with open(os.path.join(d, label + ".meta.json"), "w") as f:
            json.dump({"fs": 1000, "cc_hz": 853_450_000, "version": "test", "dsdfme_cmd": ["dsd-fme"],
                       "replay_cmd": ["replay"]}, f)
        with open(os.path.join(d, label + ".time"), "w") as f:
            f.write(TIME_V)
        out = os.path.join(d, "out.jsonl")
        with contextlib.redirect_stdout(io.StringIO()):
            dsdfme_bench.normalize(d, label, out)
        return normalized.read_jsonl(out)

    def test_console_lines_normalise(self):
        bad = bytearray(GRANT)
        bad[-1] ^= 1
        imbe = [" IMBE 18E6B242305107B2D6103A err = [0] [0] "] * 8 + [" IMBE 18E6B242305107B2D6103A err = [1] [A] "]
        lines = ([f"BENCHTSBK 1 0 0 {GRANT.hex().upper()}", f"BENCHTSBK 1 0 0 {bytes(bad).hex().upper()}",
                  f"  SVC [04] CHAN [1010] Group [{TALKGROUP}] Source [{SOURCE}]",
                  f"  Frequency: {GRANT_HZ / 1e6:.6f} MHz;",
                  f"Tuning to {GRANT_HZ} Hz. (Center Frequency: 0 Hz.) ",
                  "14:00:00 Sync: +P25p1 WACN: 00000; SYS: 000; NAC/CC: 000; RFSS: 000; Site: 000;  LDU1  "]
                 + imbe + [" LDU2 ALG ID: 0x80 KEY ID: 0x0000 MI: 0x0000000000000000", "Tuning to 853450000 Hz."])
        objects = self.write_run(tempfile.mkdtemp(dir=self.tmp), lines)
        tsbks = [o for o in objects if o["kind"] == "tsbk"]
        self.assertEqual([o["octets"] for o in tsbks], [GRANT[:10].hex()])   # the bad CRC is dropped
        voice = [o for o in objects if o["kind"] == "voice"][0]
        self.assertEqual(voice["imbe_errors"][-1], 10)
        self.assertEqual(voice["t"], 1.4)     # stamped at the ninth codeword, line 14
        call = [o for o in objects if o["kind"] == "call"][0]
        self.assertEqual((call["talkgroup"], call["source"], call["encrypted"]), (TALKGROUP, SOURCE, False))

    def test_unread_lines_are_blanked(self):
        self.assertEqual(dsdfme_bench.kept_text(" some decoded payload text"), "")
        self.assertTrue(dsdfme_bench.kept_text(" IMBE 00 err = [0] [0] "))

    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.tmp = self._dir.name

    def tearDown(self):
        self._dir.cleanup()


class RunBenchTest(unittest.TestCase):
    def test_trunker_arguments_match_the_cached_decodes(self):
        self.assertEqual(run_bench.trunker_args("old", "x.iq"),
                         ["trunk", "--input", "x.iq", "--center-freq", "852350000", "--frequency", "852350000",
                          "--modulation", "cqpsk", "--json-output", "--quality"])
        self.assertEqual(run_bench.trunker_args("cc", "x.iq"),
                         ["cc", "--input", "x.iq", "--center-freq", "852350000", "--modulation", "cqpsk",
                          "--quality"])

    def test_wav_length(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "x.wav")
            data = bytes(4 * 2400)
            fmt = struct.pack("<HHIIHH", 1, 2, 24000, 96000, 4, 16)
            with open(path, "wb") as f:
                f.write(b"RIFF" + struct.pack("<I", 36 + len(data)) + b"WAVE")
                f.write(b"fmt " + struct.pack("<I", 16) + fmt + b"data" + struct.pack("<I", len(data)) + data)
            self.assertAlmostEqual(run_bench.wav_seconds(path), 0.1)


if __name__ == "__main__":
    unittest.main()
