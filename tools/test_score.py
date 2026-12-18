"""Tests for tools/score.py. Run: python3 -m unittest discover -s tools"""

import contextlib
import io
import json
import shutil
import tempfile
import unittest
from pathlib import Path

import score


def tsbk(name, **fields):
    return {"nac": "0x5FC", "opcode": "0x00", "name": name, **fields}


def voice_frame(megahertz):
    return {"type": "voice_frame", "frequency": megahertz, "talkgroup": 1, "errors": 0}


def channel_quality(megahertz, role="voice", **counts):
    line = {"type": "channel_quality", "frequency": megahertz, "role": role,
            "frames_expected": 0, "lost": 0, "repeated": 0, "muted": 0, "ldus_missed": 0,
            "symbols": 0, "phase_error_rms_deg": None, "snr_est_db": None}
    line.update(counts)
    expected = line["frames_expected"]
    impaired = line["lost"] + line["repeated"] + line["muted"]
    line["impaired_pct"] = round(100.0 * impaired / expected, 2) if expected else None
    return line


GRANT = tsbk("GRP_V_CH_GRANT", talkgroup=7, channel=12, frequency=None)
STATUS = tsbk("RFSS_STS_BCST", site_id=12)
NETWORK = tsbk("NET_STS_BCST", system_id="0x5F2")

# Run A: one weak and one good channel, a control channel, two calls.
RUN_A = [
    STATUS,
    GRANT,
    *[voice_frame(851.625)] * 9,
    *[voice_frame(853.9)] * 20,
    NETWORK,
    {"type": "call_quality", "call_id": 1},
    {"type": "call_quality", "call_id": 2},
    channel_quality(851.625, frames_expected=10, lost=1, ldus_missed=1, symbols=100,
                    phase_error_rms_deg=12.0, snr_est_db=14.0),
    channel_quality(853.9, frames_expected=20, symbols=300,
                    phase_error_rms_deg=4.0, snr_est_db=30.0),
    channel_quality(853.45, role="control", symbols=1000,
                    phase_error_rms_deg=5.0, snr_est_db=25.0),
]

# Run B: the weak channel recovers its lost frame and the grant's
# frequency is filled in; one TSBK is new.
RUN_B = [
    STATUS,
    {**GRANT, "frequency": 851.625},
    *[voice_frame(851.625)] * 10,
    *[voice_frame(853.9)] * 20,
    tsbk("ADJ_STS_BCST", site_id=3),
    NETWORK,
    {"type": "call_quality", "call_id": 1},
    {"type": "call_quality", "call_id": 2},
    channel_quality(851.625, frames_expected=10, symbols=100,
                    phase_error_rms_deg=10.0, snr_est_db=16.0),
    channel_quality(853.9, frames_expected=20, symbols=300,
                    phase_error_rms_deg=4.0, snr_est_db=30.0),
    channel_quality(853.45, role="control", symbols=1000,
                    phase_error_rms_deg=5.0, snr_est_db=25.0),
]

WEAK = (851.625,)


class ScoreTest(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())

    def tearDown(self):
        shutil.rmtree(self.directory)

    def write(self, name, lines):
        path = self.directory / name
        path.write_text("".join(json.dumps(line) + "\n" for line in lines))
        return path

    def read(self, lines):
        return score.read_run(self.write("run.jsonl", lines))

    def test_one_run_is_scored_per_channel_class_and_total(self):
        result = score.score(self.read(RUN_A), WEAK)
        weak = result["channels"]["851.625"]
        self.assertEqual(weak["voice_frames"], 9)
        self.assertEqual(weak["impaired_pct"], 10.0)
        self.assertEqual(result["channels"]["853.45 control"]["voice_frames"], None)
        self.assertEqual(result["classes"]["weak"]["ldus_missed"], 1)
        self.assertEqual(result["classes"]["good"]["voice_frames"], 20)
        self.assertEqual(result["totals"],
                         {"voice_frames": 29, "calls": 2, "tsbk_lines": 3, "lines": 37})

    def test_class_figures_weight_by_symbols(self):
        both = score.score(self.read(RUN_A), ())["classes"]["good"]
        self.assertAlmostEqual(both["impaired_pct"], 100.0 / 30)
        self.assertAlmostEqual(both["phase_error_rms_deg"], ((100 * 144 + 300 * 16) / 400) ** 0.5)
        self.assertAlmostEqual(both["snr_est_db"], (100 * 14 + 300 * 30) / 400)

    def test_class_figures_skip_lines_without_the_figure(self):
        c4fm = channel_quality(853.45, role="control", symbols=900)
        cqpsk = channel_quality(853.45, role="control", symbols=100,
                                phase_error_rms_deg=7.0, snr_est_db=21.0)
        figures = score.class_figures([(None, c4fm), (None, cqpsk)])
        self.assertAlmostEqual(figures["phase_error_rms_deg"], 7.0)
        self.assertAlmostEqual(figures["snr_est_db"], 21.0)
        self.assertIsNone(score.class_figures([(None, c4fm)])["snr_est_db"])
        self.assertIsNone(score.class_figures([])["impaired_pct"])

    def test_two_runs_give_deltas_and_a_superset(self):
        result = score.compare(self.read(RUN_A), score.read_run(self.write("b.jsonl", RUN_B)), WEAK)
        delta = result["delta"]
        self.assertEqual(delta["channels"]["851.625"]["voice_frames"], 1)
        self.assertEqual(delta["channels"]["851.625"]["impaired_pct"], -10.0)
        self.assertEqual(delta["channels"]["853.9"]["phase_error_rms_deg"], 0.0)
        self.assertEqual(delta["classes"]["weak"]["ldus_missed"], -1)
        self.assertEqual(delta["totals"], {"voice_frames": 1, "calls": 0, "tsbk_lines": 1, "lines": 2})
        check = result["tsbk"]
        self.assertTrue(check["superset"])
        self.assertEqual((check["matched"], check["filled"]), (3, 1))
        self.assertEqual(check["extra"], [33])

    def test_a_missing_tsbk_breaks_the_superset(self):
        check = score.superset_check(self.read(RUN_A)["tsbks"],
                                     self.read([STATUS, NETWORK])["tsbks"])
        self.assertFalse(check["superset"])
        self.assertEqual((check["missing"], check["moved"]), ([2], []))

    def test_a_reordered_tsbk_breaks_the_superset(self):
        check = score.superset_check(self.read([STATUS, GRANT, NETWORK])["tsbks"],
                                     self.read([GRANT, STATUS, NETWORK])["tsbks"])
        self.assertFalse(check["superset"])
        self.assertEqual(check["missing"], [])
        self.assertEqual(len(check["moved"]), 1)
        self.assertEqual(len(check["extra"]), 1)

    def test_a_changed_or_lost_frequency_breaks_the_superset(self):
        filled = {**GRANT, "frequency": 851.625}
        for a, b in ((filled, {**GRANT, "frequency": 852.0}), (filled, GRANT)):
            check = score.superset_check(self.read([a])["tsbks"], self.read([b])["tsbks"])
            self.assertFalse(check["superset"])
            self.assertEqual(check["changed"], [(1, 1)])

    def test_a_changed_base_frequency_is_a_different_tsbk(self):
        iden = tsbk("IDEN_UP", base_frequency=851.0)
        check = score.superset_check(self.read([iden])["tsbks"],
                                     self.read([{**iden, "base_frequency": 852.0}])["tsbks"])
        self.assertEqual(check["missing"], [1])

    def test_a_cache_entry_reads_its_stdout(self):
        entry = self.directory / "entry"
        entry.mkdir()
        (entry / score.CACHE_STDOUT).write_text(json.dumps(STATUS) + "\n")
        self.assertEqual(score.read_run(entry)["lines"], 1)

    def test_main_prints_json_and_fails_a_broken_superset(self):
        a = self.write("a.jsonl", RUN_A)
        b = self.write("b.jsonl", [STATUS])
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed):
            code = score.main([str(a), str(b), "--weak", "851.625", "--json"])
        self.assertEqual(code, 2)
        self.assertFalse(json.loads(printed.getvalue())["tsbk"]["superset"])
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(score.main([str(a), str(a)]), 0)
            self.assertEqual(score.main([str(a)]), 0)


if __name__ == "__main__":
    unittest.main()
