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
# runs.txt next to itself, and fails with exit code 3 when asked to.
FAKE_BINARY = """#!/usr/bin/env python3
import json, sys
from pathlib import Path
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
        self.assertIn("user_cpu_seconds", meta)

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
