"""Tests for the head-to-head benchmark in tools/bench (#160).

Run: python3 -m unittest discover -s tools

All unit IDs, talkgroups and log lines here are synthetic; the log lines
copy only the layout of each competitor's output.
"""

import contextlib
import io
import json
import os
import shutil
import struct
import sys
import tempfile
import time
import unittest
from pathlib import Path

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


def call_quality(megahertz):
    return {"type": "call_quality", "frequency": megahertz, "talkgroup": TALKGROUP, "source": SOURCE,
            "encrypted": False}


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

    def test_withheld_messages_keep_no_argument_octets(self):
        for opcode in (0x18, 0x1C, 0x2B):
            octets = tsbk_octets(opcode, 0x00, [0x12, 0x34, 0x56, 0x78, 0x9A, 0x0B, 0x0C, 0x0D])
            self.assertEqual(normalized.tsbk_from_octets(octets[:10].hex())[3], {})
            line = {"opcode": "0x%02X" % opcode, "manufacturer_id": 0, "last_block": False}
            self.assertEqual(normalized.tsbk_from_trunker(line)[3], {})

    def test_motorola_regroup_delete_keys_like_its_octets(self):
        args = [0x0F, 0xAD, 0x0F, 0xAD, 0x0F, 0xAD, 0x0F, 0xAD]
        octets = tsbk_octets(0x01, 0x90, args)
        line = {"opcode": "0x01", "name": "MOT_GRG_DEL_CMD", "manufacturer_id": 0x90, "last_block": False,
                "supergroup": 4013, "talkgroups": [4013, 4013, 4013]}
        self.assertEqual(normalized.tsbk_from_octets(octets[:10].hex()), normalized.tsbk_from_trunker(line))
        self.assertEqual(normalized.message_name(0x90, 0x01), "MOT_GRG_DEL_CMD")

    def test_a_parsed_message_without_a_field_parser_is_an_error(self):
        line = {"opcode": "0x3F", "name": "NEW_MESSAGE", "manufacturer_id": 0x90, "last_block": False,
                "value": 1}
        with self.assertRaisesRegex(ValueError, "NEW_MESSAGE"):
            normalized.tsbk_from_trunker(line)

    def assert_octets_match_line(self, opcode, args, line):
        """The octet parse of `args` gives the same fields as trunker's `line`."""
        octets = tsbk_octets(opcode, 0x00, args)
        line = dict(line, opcode="0x%02X" % opcode, manufacturer_id=0, last_block=False)
        self.assertEqual(normalized.tsbk_from_octets(octets[:10].hex()), normalized.tsbk_from_trunker(line))

    def test_deny_rsp_additional_information_follows_the_service_type(self):
        empty = {"call_options": None, "talkgroup": None, "call_target": None, "additional": None}
        group = dict(empty, additional_info_valid=True, service_type=0, reason=0x77, call_options=0,
                     talkgroup=3773, target=0x56789A)
        self.assertEqual(normalized.tsbk_from_octets(
            tsbk_octets(0x27, 0x00, [0x80, 0x77, 0x00, 0x0E, 0xBD, 0x56, 0x78, 0x9A])[:10].hex())[3], group)
        self.assert_octets_match_line(0x27, [0x80, 0x77, 0x00, 0x0E, 0xBD, 0x56, 0x78, 0x9A], group)
        unit = dict(empty, additional_info_valid=True, service_type=4, reason=0x66, call_target=0x123456,
                    target=0x56789A)
        self.assert_octets_match_line(0x27, [0x84, 0x66, 0x12, 0x34, 0x56, 0x56, 0x78, 0x9A], unit)
        invalid = dict(empty, additional_info_valid=False, service_type=4, reason=0x66, target=0x56789A)
        self.assert_octets_match_line(0x27, [0x04, 0x66, 0x12, 0x34, 0x56, 0x56, 0x78, 0x9A], invalid)
        raw = dict(empty, additional_info_valid=True, service_type=8, reason=0x66, additional="00000C",
                   target=0x56789A)
        self.assert_octets_match_line(0x27, [0x88, 0x66, 0x00, 0x00, 0x0C, 0x56, 0x78, 0x9A], raw)

    def test_ack_rsp_fne_without_aiv_has_no_address(self):
        line = {"additional_info_valid": False, "service_type": 0x23, "source": None, "wacn": None,
                "system_id": None, "target": 0x345678}
        self.assert_octets_match_line(0x20, [0x23, 0x00, 0xFF, 0xFF, 0xFD, 0x34, 0x56, 0x78], line)

    def test_status_broadcasts_carry_the_flags(self):
        adjacent = {"lra": 1, "conventional": True, "failure": True, "valid": False, "network_active": False,
                    "system_id": "0x5F2", "rfss_id": 1, "site_id": 3, "channel": 0x01C3, "service_class": "0x70"}
        self.assert_octets_match_line(0x3C, [0x01, 0xC5, 0xF2, 0x01, 0x03, 0x01, 0xC3, 0x70], adjacent)
        rfss = {"lra": 0xCC, "roamer_reaccess_control": False, "network_active": True, "system_id": "0x0AA",
                "rfss_id": 0xE7, "site_id": 0x18, "channel": 0xD573, "service_class": "0x51"}
        self.assert_octets_match_line(0x3A, [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51], rfss)

    def test_telephone_grant_without_call_timer(self):
        line = {"service_options": 0, "channel": 7, "call_timer_ms": None, "unit": 0x345678}
        self.assert_octets_match_line(0x09, [0x00, 0x00, 0x07, 0x00, 0x00, 0x34, 0x56, 0x78], line)

    def test_new_opcodes_match_trunker_lines(self):
        """The #182 messages: octets 2-9 and the line the Rust JSON tests check."""
        cases = [
            (0x04, [0x01, 0xCB, 0x00, 0x07, 0xD1, 0x00, 0x07, 0xD2],
             {"channel": 0x01CB, "frequency": 853.875, "target": 2001, "source": 2002}),
            (0x08, [0x04, 0x01, 0xCB, 0x02, 0x58, 0x00, 0x07, 0xD3],
             {"service_options": 4, "channel": 0x01CB, "call_timer_ms": 60_000, "unit": 2003}),
            (0x15, [0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x07, 0xD4],
             {"service_options": 1, "nsapi": 1, "data_access_control": 1, "target": 2004}),
            (0x1D, [0x0A, 0x83, 0x00, 0x07, 0xD5, 0x00, 0x07, 0xD6],
             {"transmit_time_s": 10, "silent": True, "transmit_multiplier": 3, "source": 2005, "target": 2006}),
            (0x1F, [0x00, 0x00, 0x00, 0x07, 0xD7, 0x00, 0x07, 0xD8], {"target": 2007, "source": 2008}),
            (0x21, [0x88, 0x2F, 0x00, 0x00, 0x0C, 0x00, 0x07, 0xD9],
             {"additional_info_valid": True, "service_type": 8, "reason": 0x2F, "call_options": None,
              "talkgroup": None, "call_target": None, "additional": None, "target": 2009, "queue_time_s": 60}),
            (0x24, [0x00, 0x7F, 0x00, 0x07, 0xDB, 0x00, 0x07, 0xDC],
             {"class": 0, "operand": 0x7F, "function": "RADIO_INHIBIT", "arguments": 2011, "target": 2012}),
            (0x29, [0x01, 0x0C, 0x01, 0xCB, 0x00, 0xFF, 0xFF, 0x04],
             {"rfss_id": 1, "site_id": 12, "transmit_channel": 0x01CB, "receive_channel": 0xFFFF,
              "service_class": "0x04"}),
            (0x2A, [0x00, 0x00, 0x00, 0x07, 0xD7, 0x00, 0x07, 0xD8], {"target": 2007, "source": 2008}),
            (0x38, [0x02, 0x3F, 0x05, 0x40, 0x3F, 0xFF, 0xFF, 0x03],
             {"wuid_validity": 2, "wuid_validity_minutes": 300, "services_available": "0x3F0540",
              "services_supported": "0x3FFFFF", "request_priority_level": 3}),
        ]
        for opcode, args, line in cases:
            with self.subTest(opcode=hex(opcode)):
                self.assert_octets_match_line(opcode, args, line)
                self.assertNotEqual(normalized.message_name(0, opcode)[:4], "MFID")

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

    def test_patch_lines_do_not_move_the_voice_times(self):
        lines = [sync_line(2, 0, 0.0), trunker_grant(), frame(851.0), trunker_grant(),
                 sync_line(2, 400, 3.0)]
        patch = {"type": "patch_started", "supergroup": TALKGROUP, "members": [TALKGROUP],
                 "stream_seconds": 1.0}
        with_patch = lines[:2] + [patch] + lines[2:]
        outputs = []
        for run in (lines, with_patch):
            entry = Path(tempfile.mkdtemp())
            self.addCleanup(shutil.rmtree, entry)
            (entry / "meta.json").write_text("{}")
            (entry / "stdout.jsonl").write_text("".join(json.dumps(line) + "\n" for line in run))
            outputs.append(trunker_normalize.normalize(str(entry))[1:])
        self.assertEqual(outputs[0], outputs[1])
        self.assertTrue(any(record["kind"] == "voice" for record in outputs[0]))

    def test_without_two_sync_broadcasts_there_is_no_clock(self):
        self.assertIsNone(trunker_normalize.line_times([sync_line(2, 0, 0.0), trunker_grant()]))

    STEP = 0.02   # one line per 20 ms, the frame spacing

    def ldus(self, lines):
        times = [n * self.STEP for n in range(len(lines))]
        return trunker_normalize.voice_and_calls(lines, times)

    def voice(self, lines):
        return [o for o in self.ldus(lines) if o["kind"] == "voice"]

    def test_frames_group_into_typed_ldus_and_a_call(self):
        f = 851.0125
        lines = ([frame(f)] * 7 + [{"type": "link_control", "frequency": f}, frame(f),
                                   {"type": "data_fragment", "frequency": f}, frame(f, 2)]
                 + [frame(f)] * 7 + [{"type": "crypto_control", "frequency": f}] + [frame(f)] * 2
                 + [call_quality(f)])
        out = self.ldus(lines)
        voice = [o for o in out if o["kind"] == "voice"]
        self.assertEqual([v["frame"] for v in voice], ["LDU1", "LDU2"])
        self.assertEqual(voice[0]["imbe_errors"], [0] * 8 + [2])
        self.assertAlmostEqual(voice[0]["t"], 10 * self.STEP)
        call = [o for o in out if o["kind"] == "call"][0]
        self.assertEqual((call["start"], call["talkgroup"]), (0.0, TALKGROUP))
        self.assertAlmostEqual(call["end"], 20 * self.STEP)

    def test_markers_fix_ldu_boundaries(self):
        f = 851.0125
        li = {"type": "link_control", "frequency": f}
        es = {"type": "crypto_control", "frequency": f}
        # A cut LDU of three frames, a full LDU1, an LDU whose LC or ES did not
        # decode, an LDU1 cut after its eighth frame, a terminator's LC.
        lines = ([frame(f)] * 3 + [frame(f)] * 7 + [li] + [frame(f)] * 2 + [frame(f)] * 9
                 + [frame(f)] * 7 + [li, frame(f), li])
        voice = self.voice(lines)
        shapes = [(v["frame"], v["imbe_errors"] is not None) for v in voice]
        self.assertEqual(shapes, [(None, False), ("LDU1", True), (None, True), ("LDU1", False)])
        self.assertAlmostEqual(voice[-1]["t"], (len(lines) - 2) * self.STEP)
        self.assertEqual(self.voice([frame(f)] * 7 + [es] + [frame(f)] * 2)[0]["frame"], "LDU2")

    def test_a_call_closed_mid_ldu_does_not_split_it(self):
        # trunker closes one call and opens the next inside an LDU (a re-grant).
        f = 852.575
        li = {"type": "link_control", "frequency": f}
        lines = [frame(f)] * 7 + [li] + [frame(f)] * 2 + [frame(f)] * 3 + [call_quality(f)] + [frame(f)] * 4 \
            + [li] + [frame(f)] * 2 + [call_quality(f)]
        voice = self.voice(lines)
        self.assertEqual([(v["frame"], v["imbe_errors"] is not None) for v in voice],
                         [("LDU1", True), ("LDU1", True)])

    def test_a_terminator_link_control_is_not_an_ldu_marker(self):
        # An LDU2, then an LDU1 whose own LC did not decode, then the TDULC's LC.
        f = 852.6875
        es = {"type": "crypto_control", "frequency": f}
        li = {"type": "link_control", "frequency": f}
        voice = self.voice([frame(f)] * 7 + [es] + [frame(f)] * 2 + [frame(f)] * 9 + [call_quality(f), li, li])
        self.assertEqual([(v["frame"], v["imbe_errors"] is not None) for v in voice],
                         [("LDU2", True), (None, True)])

    def test_a_gap_or_a_header_ends_a_stream(self):
        f = 851.0125
        li = {"type": "link_control", "frequency": f}
        header = {"type": "voice_header", "frequency": f}
        # Four frames cut short, then (after a header) a new transmission.
        voice = self.voice([frame(f)] * 4 + [header] + [frame(f)] * 7 + [li] + [frame(f)] * 2)
        self.assertEqual([(v["frame"], len(v["imbe_errors"] or [])) for v in voice], [(None, 0), ("LDU1", 9)])
        times = [0.0, 0.02, 0.04, 0.5] + [0.5 + 0.02 * n for n in range(1, 10)]
        lines = [frame(f)] * 3 + [frame(f)] * 7 + [li] + [frame(f)] * 2
        out = trunker_normalize.voice_and_calls(lines, times)
        self.assertEqual([v["frame"] for v in out if v["kind"] == "voice"], [None, "LDU1"])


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
        self.assertEqual(rows["op25"]["in_trunker"], 2)
        self.assertEqual(rows["op25"]["missing_from_trunker"], 1)
        self.assertFalse(rows["op25"]["trunker_superset"])
        self.assertEqual(rows["op25"]["trunker_only_vs_this"], 1)
        # d is in both competitors (0.2 s apart), so in neither's "only" list.
        self.assertEqual(rows["op25"]["only_this_decoder"], 0)
        self.assertEqual(rows["trunker"]["only_this_decoder"], 0)
        self.assertEqual(rows["sdrtrunk"]["time_error_p90_s"], 0)

    def clocked(self, decoder, tsbks):
        """A run whose clock is set by one SYNC_BCST at t = 1 s."""
        sync = octet_tsbk(1.0, tsbk_octets(0x30, 0x00, sync_args(2, 400), last=True))
        return scoreboard.Run(run_objects(decoder, [sync] + tsbks))

    def test_a_swap_of_a_millisecond_is_not_a_loss(self):
        x, y = status(1, 5.0), status(2, 5.010)
        runs = [self.clocked("trunker", [x, y]),
                self.clocked("sdrtrunk", [dict(y, t=5.009), dict(x, t=5.010)])]
        row = scoreboard.control(runs, "sdrtrunk")[1]
        self.assertEqual((row["in_trunker"], row["missing_from_trunker"], row["only_this_decoder"]), (3, 0, 0))
        self.assertTrue(row["trunker_superset"])

    def test_a_far_copy_of_a_repeated_message_is_not_the_same_message(self):
        runs = [self.clocked("trunker", [status(1, 2.0)]),
                self.clocked("op25", [status(1, 2.0), status(1, 3.0)])]
        row = scoreboard.control(runs, "trunker")[1]
        self.assertEqual((row["in_trunker"], row["missing_from_trunker"]), (2, 1))
        self.assertFalse(row["trunker_superset"])

    def test_window_matching_is_maximal(self):
        # The greedy pass must not let b at 1.4 take a at 1.0 from b at 0.9.
        pairs = scoreboard.window_pairs(["k", "k"], [1.0, 1.8], ["k", "k"], [0.9, 1.4], 0.5)
        self.assertEqual(pairs, [(0, 0), (1, 1)])
        self.assertEqual(scoreboard.window_pairs(["k"], [None], ["k"], [1.0], 0.5), [])

    def test_one_decoder_has_no_only_this_decoder(self):
        rows = scoreboard.control([self.clocked("trunker", [status(1, 2.0)])], "trunker")
        self.assertIsNone(rows[0]["only_this_decoder"])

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


class VoiceQualityTest(unittest.TestCase):
    def test_quality_over_shared_ldus_ignores_ldus_one_decoder_alone_has(self):
        sync = octet_tsbk(1.0, tsbk_octets(0x30, 0x00, sync_args(2, 400), last=True))
        other = dict(ldu(20.0), freq_hz=GRANT_HZ + 12_500)
        runs = [scoreboard.Run(run_objects("trunker", [sync], [ldu(10.0, errors=1), ldu(10.18)])),
                scoreboard.Run(run_objects("sdrtrunk", [sync], [ldu(10.03, errors=1), ldu(10.21), other]))]
        row = scoreboard.voice(runs)["quality"][1]
        self.assertEqual(row["ldus"], 3)
        self.assertEqual(row["clean_pct"], 66.67)                     # its own LDUs, the extra one included
        self.assertEqual((row["paired_ldus"], row["paired_clean_pct"], row["paired_trunker_clean_pct"]),
                         (2, 50.0, 50.0))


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

    def test_a_coarse_clock_gives_no_timing_and_sets_no_earliest_ldu(self):
        runs = self.runs()
        objects = run_objects("dsd-fme", runs[0].tsbks, [ldu(10.42)], clock="wall")
        objects[0]["time_resolution_s"] = 0.1
        runs[3] = scoreboard.Run(objects)
        rows = {r["decoder"]: r for r in scoreboard.transmissions(runs)["decoders"]}
        self.assertEqual(rows["trunker"]["first_ldu_late_pct"], 0.0)   # not late against dsd-fme's 10.42
        self.assertEqual(rows["dsd-fme"]["captured"], 1)
        self.assertIsNone(rows["dsd-fme"]["latency_median_s"])
        self.assertIsNone(rows["dsd-fme"]["first_ldu_lost_pct"])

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


LOG_UTC_OFFSET_S = -8 * 3600    # the log's local time is UTC-8


@contextlib.contextmanager
def time_zone(zone):
    """Run the block with the process time zone set to `zone`."""
    old = os.environ.get("TZ")
    os.environ["TZ"] = zone
    time.tzset()
    try:
        yield
    finally:
        if old is None:
            del os.environ["TZ"]
        else:
            os.environ["TZ"] = old
        time.tzset()


class Op25Test(unittest.TestCase):
    def normalize(self, text, offset_known=True, duration=10.0):
        """Normalise `text` as an OP25 log that started reading at its first stamp."""
        with tempfile.TemporaryDirectory() as run_dir:
            with open(os.path.join(run_dir, "stderr.log"), "w") as f:
                f.write(text)
            with open(os.path.join(run_dir, "time.txt"), "w") as f:
                f.write(TIME_V)
            start = op25_normalize.stamp_seconds("12/18/26 14:00:00.000000") - LOG_UTC_OFFSET_S
            meta = {"recording": {"duration_s": duration}, "first_read_epoch": start,
                    "eof_epoch": start + duration, "launch_epoch": start - 0.2,
                    "args": {"app": "multi", "cc_hz": 853_450_000}, "cmd": ["multi_rx.py"], "config_text": ""}
            if offset_known:
                meta["log_utc_offset_s"] = LOG_UTC_OFFSET_S
            with open(os.path.join(run_dir, "run_meta.json"), "w") as f:
                json.dump(meta, f)
            return op25_normalize.normalize(run_dir, "test")

    def log(self, errors=None):
        grant = " ".join("%02x" % b for b in GRANT)
        imbe = "".join(IMBE_LINE.format(e=e) for e in (errors or [0] * 8 + [3]))
        return OP25_LINES.format(grant=grant, tg=TALKGROUP, src=SOURCE, imbe=imbe)

    def test_log_lines_normalise(self):
        objects = self.normalize(self.log())
        run, rest = objects[0], objects[1:]
        self.assertEqual((run["cpu_user_s"], run["cpu_sys_s"], run["wall_s"], run["max_rss_kb"]),
                         (2.5, 1.25, 65.9, 2048))
        tsbks = [o for o in rest if o["kind"] == "tsbk"]
        self.assertEqual([o["octets"] for o in tsbks], [GRANT[:10].hex()])   # the CC receiver's only
        voice = [o for o in rest if o["kind"] == "voice"]
        self.assertEqual((voice[0]["freq_hz"], voice[0]["imbe_errors"][-1]), (851_206_250, 3))
        call = [o for o in rest if o["kind"] == "call"][0]
        self.assertEqual((call["talkgroup"], call["source"], call["encrypted"]), (TALKGROUP, SOURCE, False))
        self.assertEqual(tsbks[0]["t"], 1.0)

    def test_the_time_zone_does_not_matter(self):
        outputs = []
        for zone in ("UTC", "PST8PDT", "Asia/Kolkata"):
            with time_zone(zone):
                outputs.append([self.normalize(self.log()), self.normalize(self.log(), offset_known=False)])
        self.assertTrue(all(o == outputs[0] for o in outputs))
        self.assertEqual(outputs[0][0], outputs[0][1])   # the offset inferred from the launch time

    def test_a_clock_that_maps_outside_the_recording_stops(self):
        with self.assertRaises(SystemExit):
            self.normalize(self.log(), duration=0.5)

    def test_short_ldus_garbage_failed_tunes_and_duplicates(self):
        text = self.log(errors=[0] * 5)   # an LDU with five of its nine IMBE lines
        text += "12/18/26 14:00:04.000000 [2] garbage line \x00\n"
        objects = self.normalize(text)
        self.assertEqual([o for o in objects if o["kind"] == "voice"], [])
        self.assertEqual(objects[0]["counts"]["incomplete_ldus"], 0)
        # A call whose tune failed is dropped.
        failed = self.log().replace("[1] Tuning to frequency 851.206250",
                                    "[1] Unable to tune sdr0 to frequency 851.206250")
        self.assertEqual([o for o in self.normalize(failed) if o["kind"] == "call"], [])
        # The same LDU from a second receiver on the channel is counted once.
        copy = [line.replace(" [1] ", " [2] ").replace("14:00:01.7", "14:00:01.8")
                for line in self.log().splitlines(True) if " [1] " in line and ("LDU1" in line or "IMBE" in line)]
        tune = "12/18/26 14:00:01.750000 [2] Tuning to frequency 851.206250\n"
        objects = self.normalize(self.log() + tune + "".join(copy))
        self.assertEqual(len([o for o in objects if o["kind"] == "voice"]), 1)
        self.assertEqual(objects[0]["counts"]["duplicate_ldus_dropped"], 1)

    def test_only_the_lines_the_normaliser_reads_are_kept(self):
        self.assertTrue(op25_run.KEPT_LINES.search(b"[1] IMBE (CLEARTEXT) 00 errs 0"))
        self.assertIsNone(op25_run.KEPT_LINES.search(b"[0] something else entirely"))


class SdrtrunkTest(unittest.TestCase):
    def test_tap_normalises(self):
        rate, header = 65536, 20   # one replay buffer per second
        tap = [
            {"k": "anchor", "w": 1000, "loc": 65536 + header},
            {"k": "anchor", "w": 2000, "loc": 2 * 65536 + header},
            {"k": "msg", "w": 2500, "freq": 853_450_000, "traffic": False, "valid": True, "bits": 96,
             "hex": GRANT.hex().upper()},
            {"k": "msg", "w": 2499, "freq": 853_450_000, "traffic": False, "valid": True, "bits": 96,
             "hex": IDEN.hex().upper()},
            {"k": "msg", "w": 1600, "freq": 853_450_000, "traffic": False, "valid": False,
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
        self.assertEqual(kinds, ["run", "tsbk", "tsbk", "voice", "call"])   # invalid and data events dropped
        # The second buffer starts one second in (after the header); 0.5 s into it.
        self.assertEqual((objects[1]["octets"], objects[1]["t"]), (GRANT[:10].hex(), 1.5))
        # Emission order is kept, though this TSBK's time is 1 ms earlier.
        self.assertEqual((objects[2]["octets"], objects[2]["t"]), (IDEN[:10].hex(), 1.499))
        self.assertEqual(objects[3]["t"], 0.7)
        self.assertEqual((objects[4]["talkgroup"], objects[4]["source"], objects[4]["start"]),
                         (TALKGROUP, SOURCE, 0.5))


class DsdfmeTest(unittest.TestCase):
    def write_run(self, d, lines, label="x"):
        with open(os.path.join(d, label + ".err.tsv"), "w") as f:
            for n, text in enumerate(lines):
                f.write(f"{100.0 + n * 0.1:.6f}\t{text}\n")
            f.write("a line without its arrival time\n")
        with open(os.path.join(d, label + ".replay.log"), "w") as f:
            f.write("L 99.0 listening 1\n\nT 100.0 0\nT 110.0 10000\nE 110.0 10000\n")
        with open(os.path.join(d, label + ".meta.json"), "w") as f:
            json.dump({"fs": 1000, "cc_hz": 853_450_000, "version": "test", "dsdfme_cmd": ["dsd-fme"],
                       "replay_cmd": ["replay"]}, f)
        with open(os.path.join(d, label + ".time"), "w") as f:
            f.write(TIME_V)
        out = os.path.join(d, label + ".jsonl")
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

    def test_the_two_configs_merge(self):
        d = tempfile.mkdtemp(dir=self.tmp)
        cc = self.write_run(d, [f"BENCHTSBK 1 0 0 {GRANT.hex().upper()}"], label="cc")
        trunk = self.write_run(d, [f"BENCHTSBK 1 0 0 {GRANT.hex().upper()}", f"Tuning to {GRANT_HZ} Hz."],
                               label="trunk")
        self.assertIsInstance(cc[0]["config"], str)
        out = os.path.join(d, "merged.jsonl")
        dsdfme_bench.merge(os.path.join(d, "cc.jsonl"), os.path.join(d, "trunk.jsonl"), out)
        merged = normalized.read_jsonl(out)
        self.assertEqual([o["kind"] for o in merged], ["run", "tsbk"])   # TSBKs from cc only
        self.assertEqual(merged[0]["cpu_user_s"], 5.0)                   # both runs' CPU
        self.assertIsInstance(merged[0]["config"], str)
        self.assertEqual(merged[0]["time_resolution_s"], dsdfme_bench.TIME_RESOLUTION_S)
        self.assertEqual(len(trunk), 2)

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
        self.assertEqual(run_bench.trunker_args("rush", "x.wav"),
                         ["trunk", "--input", "x.wav", "--frequency", "853450000", "--modulation", "cqpsk",
                          "--json-output", "--quality"])
        self.assertEqual(run_bench.trunker_args("old", "x.iq"),
                         ["trunk", "--input", "x.iq", "--center-freq", "852350000", "--frequency", "852350000",
                          "--modulation", "cqpsk", "--json-output", "--quality"])
        self.assertEqual(run_bench.trunker_args("cc", "x.iq"),
                         ["cc", "--input", "x.iq", "--center-freq", "852350000", "--modulation", "cqpsk",
                          "--quality"])

    def test_wav_layout_and_length(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "x.wav")
            data = bytes(4 * 2400)
            fmt = struct.pack("<HHIIHH", 1, 2, 24000, 96000, 4, 16)
            with open(path, "wb") as f:
                f.write(b"RIFF" + struct.pack("<I", 36 + len(data)) + b"WAVE")
                f.write(b"fmt " + struct.pack("<I", 16) + fmt + b"data" + struct.pack("<I", len(data)) + data)
            self.assertEqual(normalized.wav_layout(path), (44, len(data), 24000, 2, 16))
            self.assertAlmostEqual(run_bench.seconds(path, 24000), 0.1)
            raw = os.path.join(d, "x.iq")
            with open(raw, "wb") as f:
                f.write(bytes(8 * 2400))
            self.assertIsNone(normalized.wav_layout(raw))
            self.assertAlmostEqual(run_bench.seconds(raw, 24000), 0.1)

    def test_a_missing_recording_stops_before_anything_is_written(self):
        with tempfile.TemporaryDirectory() as d:
            out = os.path.join(d, "board")
            with self.assertRaises(SystemExit) as stop, contextlib.redirect_stderr(io.StringIO()):
                run_bench.main(["--p25", "p25", "--work", d, "--out-dir", out, "--recordings", "cc",
                                "--cc", os.path.join(d, "absent.iq")])
            self.assertIn("absent.iq", str(stop.exception))
            self.assertFalse(os.path.exists(out))

    def test_competitors_without_paths_are_skipped_and_done_ones_reused(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertIn("--dsdfme", run_bench.missing([("--dsdfme", None)]))
            self.assertIn("nowhere", run_bench.missing([("--sdrtrunk", os.path.join(d, "nowhere"))]))
            self.assertIsNone(run_bench.missing([("--work", d)]))
            open(os.path.join(d, "op25_cc.jsonl"), "w").close()
            self.assertEqual(run_bench.todo("op25", ["cc", "old"], d, rerun=False), ["old"])
            self.assertEqual(run_bench.todo("op25", ["cc", "old"], d, rerun=True), ["cc", "old"])


def read_bytes(path):
    with open(path, "rb") as f:
        return f.read()


class ScoreboardFilesTest(unittest.TestCase):
    def write(self, d, name, objects):
        with open(os.path.join(d, name), "w") as f:
            f.write("".join(json.dumps(o) + "\n" for o in objects))

    def test_a_file_without_a_run_line_is_skipped(self):
        with tempfile.TemporaryDirectory() as d:
            self.write(d, "op25_cc.jsonl", [status(1, 1.0)])
            with contextlib.redirect_stderr(io.StringIO()) as err:
                self.assertEqual(scoreboard.load_dir(d), {})
            self.assertIn("op25_cc.jsonl", err.getvalue())

    def test_a_malformed_record_names_its_file_and_line(self):
        with tempfile.TemporaryDirectory() as d:
            self.write(d, "op25_cc.jsonl", run_objects("op25", [status(1, 1.0), {"kind": "tsbk", "t": 2.0}]))
            with self.assertRaises(SystemExit) as stop:
                scoreboard.load_dir(d)
            self.assertIn("op25_cc.jsonl:3", str(stop.exception))

    def test_the_scoreboard_is_byte_identical_run_to_run(self):
        cc = [octet_tsbk(0.5, IDEN), octet_tsbk(1.0, tsbk_octets(0x30, 0x00, sync_args(2, 400), last=True)),
              octet_tsbk(10.0, GRANT)]
        with tempfile.TemporaryDirectory() as d:
            self.write(d, "trunker_old.jsonl", run_objects("trunker", cc, [ldu(10.6), ldu(10.78)]))
            self.write(d, "sdrtrunk_old.jsonl", run_objects("sdrtrunk", cc, [ldu(10.61)]))
            outputs = []
            for n in range(2):
                out = os.path.join(d, f"board{n}")
                with contextlib.redirect_stdout(io.StringIO()):
                    scoreboard.main(["--in-dir", d, "--out-dir", out, "--seconds", "old=20"])
                outputs.append({name: read_bytes(os.path.join(out, name)) for name in sorted(os.listdir(out))})
        self.assertEqual(sorted(outputs[0]), ["old.json", "old.md", "summary.md"])
        self.assertEqual(outputs[0], outputs[1])


if __name__ == "__main__":
    unittest.main()
