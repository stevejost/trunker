"""Tests for tools/signal_client.py. Run: python3 -m unittest discover -s tools"""

import json
import unittest
from pathlib import Path

import signal_client

# The wire crate's golden frames (crates/wire/tests/fixtures.rs).
FIXTURES = Path(__file__).resolve().parent.parent / "clients/packages/protocol/fixtures"


def fixture(name):
    return (FIXTURES / f"{name}.bin").read_bytes()


class FramingTest(unittest.TestCase):
    def test_the_subscribe_commands_match_the_golden_frames(self):
        band = signal_client.subscribe_command("1h")
        command = json.loads(signal_client.split_frames(band)[0][0][1])
        golden = json.loads(signal_client.split_frames(fixture("command_signal_subscribe_band"))[0][0][1])
        self.assertEqual(command, golden)
        inspect = signal_client.subscribe_command("5m", 851_012_500)
        frames, _ = signal_client.split_frames(inspect)
        golden = signal_client.split_frames(fixture("command_signal_subscribe"))[0]
        self.assertEqual(frames[0][0], signal_client.KIND_COMMAND)
        self.assertEqual(json.loads(frames[0][1]), json.loads(golden[0][1]))

    def test_the_client_asks_for_no_audio(self):
        frames, rest = signal_client.split_frames(signal_client.no_audio_command())
        self.assertEqual(rest, b"")
        self.assertEqual(json.loads(frames[0][1]), {"type": "subscribe", "targets": []})

    def test_partial_frames_wait_for_the_rest(self):
        stream = fixture("signal_info") + fixture("signal_spectrum")
        frames, rest = signal_client.split_frames(stream[:-3])
        self.assertEqual([kind for kind, _ in frames], [signal_client.KIND_SIGNAL_EVENT])
        frames, rest = signal_client.split_frames(rest + stream[-3:])
        self.assertEqual([kind for kind, _ in frames], [signal_client.KIND_SIGNAL_DATA])
        self.assertEqual(rest, b"")

    def test_a_zero_length_frame_is_an_error(self):
        with self.assertRaises(ValueError):
            signal_client.split_frames(b"\0\0\0\0")


class LinesTest(unittest.TestCase):
    def test_the_spectrum_row_is_read_with_the_info_axis(self):
        frames, _ = signal_client.split_frames(fixture("signal_info") + fixture("signal_spectrum"))
        state = {}
        info, row = signal_client.lines(frames, state, rows=True)
        self.assertEqual(info["type"], "info")
        axis = info["spectrum"]
        stream_ms, levels = signal_client.decode_spectrum(frames[1][1])
        self.assertEqual(row["stream_ms"], stream_ms)
        peak = levels.index(max(levels))
        self.assertEqual(row["peak_hz"], axis["first_hz"] + (peak + 0.5) * axis["column_hz"])
        self.assertEqual(row["peak_dbfs_hz"],
                         round(axis["min_dbfs_hz"] + axis["step_db"] * max(levels), 1))
        self.assertEqual(len(row["levels_dbfs_hz"]), len(levels))

    def test_a_row_before_the_info_keeps_its_raw_levels(self):
        frames, _ = signal_client.split_frames(fixture("signal_spectrum"))
        (row,) = signal_client.lines(frames, {})
        self.assertIn("levels", row)
        self.assertNotIn("peak_hz", row)

    def test_other_events_pass_and_other_kinds_and_subtypes_are_skipped(self):
        unknown_subtype = signal_client.encode_frame(signal_client.KIND_SIGNAL_DATA,
                                                     bytes([9]) + bytes(8) + b"\x01")
        call_event = signal_client.encode_frame(2, b'{"type":"call_start"}')
        stream = fixture("signal_table") + unknown_subtype + call_event + fixture("signal_refused")
        frames, _ = signal_client.split_frames(stream)
        types = [line["type"] for line in signal_client.lines(frames, {})]
        self.assertEqual(types, ["table", "refused"])

    def test_short_signal_data_is_an_error(self):
        with self.assertRaises(ValueError):
            signal_client.decode_spectrum(b"\x01\x00")


if __name__ == "__main__":
    unittest.main()
