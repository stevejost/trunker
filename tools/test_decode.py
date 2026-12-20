"""Tests for tools/decode.py. Run: python3 -m unittest discover -s tools"""

import contextlib
import io
import json
import os
import shutil
import stat
import tempfile
import unittest
from pathlib import Path

import decode

# A stand-in for p25: prints its arguments as JSON, counts its runs in
# runs.txt next to itself (not --version), and fails with exit code 3
# when asked to.
FAKE_BINARY = """#!/usr/bin/env python3
import json, sys
from pathlib import Path
if sys.argv[1:] == ["--version"]:
    print("p25 0.0.0")
    sys.exit(0)
with open(Path(__file__).with_name("runs.txt"), "a") as runs:
    runs.write("run\\n")
if "--fail" in sys.argv:
    print("bad input", file=sys.stderr)
    sys.exit(3)
print(json.dumps({"args": sys.argv[1:]}))
print("decoded", file=sys.stderr)
"""


class DecodeCacheTest(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())
        self.cache = self.directory / "cache"
        self.binary = self.directory / "p25"
        self.binary.write_text(FAKE_BINARY)
        self.binary.chmod(self.binary.stat().st_mode | stat.S_IXUSR)
        self.input = self.directory / "capture.iq"
        self.input.write_bytes(b"\0" * 16)
        self.args = ["trunk", "--input", str(self.input), "--quality"]

    def tearDown(self):
        shutil.rmtree(self.directory)

    def runs(self):
        runs = self.binary.with_name("runs.txt")
        return len(runs.read_text().splitlines()) if runs.exists() else 0

    def key(self, args=None):
        args = self.args if args is None else args
        binary_sha256 = decode.file_sha256(self.binary)
        return decode.cache_key(binary_sha256, args, decode.input_identity(args))

    def test_key_is_stable_when_nothing_changes(self):
        self.assertEqual(self.key(), self.key())

    def test_key_changes_with_the_binary(self):
        before = self.key()
        self.binary.write_text(FAKE_BINARY + "# rebuilt\n")
        self.assertNotEqual(before, self.key())

    def test_key_changes_with_the_arguments(self):
        self.assertNotEqual(self.key(), self.key(self.args[:-1]))
        self.assertNotEqual(self.key(), self.key(self.args + ["--modulation", "c4fm"]))

    def test_key_changes_with_the_input_size_and_mtime(self):
        before = self.key()
        os.utime(self.input, ns=(1, 1))
        touched = self.key()
        self.assertNotEqual(before, touched)
        self.input.write_bytes(b"\0" * 32)
        os.utime(self.input, ns=(1, 1))
        self.assertNotEqual(touched, self.key())

    def test_key_changes_when_an_argument_file_is_edited(self):
        params = self.directory / "p.json"
        params.write_text('{"agc.alpha": 0.01}')
        args = ["debug", "probe", "--input", str(self.input), "--params", str(params)]
        files = decode.argument_files(args)
        self.assertEqual(list(files), [str(params.resolve())])
        before = decode.cache_key("b", args, decode.input_identity(args), files)
        params.write_text('{"agc.alpha": 0.02}')
        files = decode.argument_files([*args[:-2], f"--params={params}"])
        after = decode.cache_key("b", args, decode.input_identity(args), files)
        self.assertNotEqual(before, after)

    def test_key_changes_when_the_inputs_sidecar_is_edited(self):
        sidecar = self.directory / "capture.iq.json"
        self.assertEqual(decode.argument_files(self.args), {})
        sidecar.write_text('{"center_frequency_hz": 852453125}')
        files = decode.argument_files(self.args)
        self.assertEqual(list(files), [str(sidecar.resolve())])
        identity = decode.input_identity(self.args)
        before = decode.cache_key("b", self.args, identity, files)
        sidecar.write_text('{"center_frequency_hz": 852350000}')
        after = decode.cache_key("b", self.args, identity, decode.argument_files(self.args))
        self.assertNotEqual(before, after)

    def test_key_without_files_or_environment_is_the_old_key(self):
        identity = decode.input_identity(self.args)
        self.assertEqual(
            decode.cache_key("b", self.args, identity),
            decode.cache_key("b", self.args, identity, {}, {}),
        )

    def test_key_changes_with_rust_log(self):
        identity = decode.input_identity(self.args)
        plain = decode.cache_key("b", self.args, identity, {}, {})
        logged = decode.cache_key("b", self.args, identity, {}, {"RUST_LOG": "debug"})
        self.assertNotEqual(plain, logged)
        saved = os.environ.get("RUST_LOG")
        os.environ["RUST_LOG"] = "debug"
        try:
            self.assertEqual(decode.environment()["RUST_LOG"], "debug")
        finally:
            if saved is None:
                del os.environ["RUST_LOG"]
            else:
                os.environ["RUST_LOG"] = saved

    def test_a_decode_that_writes_files_is_refused(self):
        for extra in (["--tap-dir", "taps"], ["--audio-file=a.wav"], ["-o", "x.cf32"]):
            with self.assertRaisesRegex(decode.CacheError, "not cached"):
                decode.cached_decode(self.cache, self.binary, self.args + extra)
        self.assertEqual(self.runs(), 0)

    def test_a_binary_rebuilt_during_the_decode_is_not_cached(self):
        rebuilt = FAKE_BINARY.replace(
            'print("decoded", file=sys.stderr)',
            'print("decoded", file=sys.stderr)\n'
            'Path(__file__).write_text(Path(__file__).read_text() + "# rebuilt\\n")',
        )
        self.binary.write_text(rebuilt)
        with self.assertRaisesRegex(decode.CacheError, "changed during the decode"):
            decode.cached_decode(self.cache, self.binary, self.args)
        self.assertEqual(list(self.cache.iterdir()), [])

    def test_input_forms_are_recognised(self):
        path = str(self.input)
        for args in (["cc", "-i", path], ["cc", f"--input={path}"], ["cc", "--input", path]):
            self.assertEqual(decode.input_path(args), path)

    def test_a_decode_without_an_input_file_is_refused(self):
        with self.assertRaisesRegex(decode.CacheError, "no --input"):
            decode.input_identity(["cc", "--device", "rtlsdr"])
        with self.assertRaisesRegex(decode.CacheError, "stdin"):
            decode.input_identity(["cc", "--input", "-"])
        with self.assertRaisesRegex(decode.CacheError, "cannot read input"):
            decode.input_identity(["cc", "--input", str(self.directory / "absent.iq")])

    def test_a_miss_decodes_and_a_hit_does_not(self):
        entry, hit = decode.cached_decode(self.cache, self.binary, self.args)
        self.assertFalse(hit)
        self.assertEqual(self.runs(), 1)
        output = json.loads((entry / decode.STDOUT_NAME).read_text())
        self.assertEqual(output["args"], self.args)
        self.assertEqual((entry / decode.STDERR_NAME).read_text(), "decoded\n")
        meta = json.loads((entry / decode.META_NAME).read_text())
        self.assertEqual(meta["args"], self.args)
        self.assertEqual(meta["binary_sha256"], decode.file_sha256(self.binary))
        self.assertIn("cwd_git_describe", meta)
        self.assertEqual(meta["binary_version"], "p25 0.0.0")
        for figure in ("wall_seconds", "user_cpu_seconds", "system_cpu_seconds", "max_rss_kb"):
            self.assertIn(figure, meta)

        again, hit = decode.cached_decode(self.cache, self.binary, self.args)
        self.assertTrue(hit)
        self.assertEqual(again, entry)
        self.assertEqual(self.runs(), 1)

    def test_a_failed_decode_leaves_no_entry(self):
        args = self.args + ["--fail"]
        with self.assertRaisesRegex(decode.CacheError, "exited with 3.*\n.*bad input"):
            decode.cached_decode(self.cache, self.binary, args)
        self.assertEqual(list(self.cache.iterdir()), [])
        decode.cached_decode(self.cache, self.binary, self.args)
        self.assertEqual(self.runs(), 2)

    def test_main_prints_the_entry(self):
        argv = ["--cache", str(self.cache), "--bin", str(self.binary), "--", *self.args]
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed), contextlib.redirect_stderr(io.StringIO()):
            code = decode.main(argv)
        self.assertEqual(code, 0)
        (entry,) = self.cache.iterdir()
        self.assertEqual(printed.getvalue(), f"{entry}\n")


if __name__ == "__main__":
    unittest.main()
