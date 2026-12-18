#!/usr/bin/env python3
"""Run a `p25` file decode through a cache, so nobody decodes it twice.

Usage:
    tools/decode.py --cache DIR --bin PATH/TO/p25 -- trunk --input FILE ...

Everything after `--` is passed to the binary unchanged. The decode is
keyed on

- the SHA-256 of the binary (not a git commit, so an uncommitted build
  gets its own entries),
- the exact argument list, and
- the input file's resolved path, size and modification time.

A hit prints the entry's directory and returns at once. A miss runs the
decode in the foreground, writes the entry into a temporary directory and
renames it into place, so a failed or interrupted run leaves no entry.
Each entry holds stdout.jsonl, stderr.log and meta.json (arguments, binary
hash, `git describe` of the working directory, wall time, user CPU time).

Only stdout and stderr are cached: audio files a decode writes elsewhere
are not. Standard library only; see docs/TUNING.md.
"""

import argparse
import hashlib
import json
import os
import resource
import shutil
import subprocess
import sys
import time
from pathlib import Path

# Environment variable naming the cache directory when --cache is absent.
CACHE_VARIABLE = "TRUNKER_DECODE_CACHE"
# Hex digits of the key used as the entry's directory name.
KEY_LENGTH = 24
# Bytes read at a time when hashing the binary.
HASH_CHUNK_BYTES = 1 << 20
# Flags that name the input file.
INPUT_FLAGS = ("--input", "-i")

STDOUT_NAME = "stdout.jsonl"
STDERR_NAME = "stderr.log"
META_NAME = "meta.json"


class CacheError(Exception):
    """A decode that cannot be cached, or that failed."""


def file_sha256(path):
    """SHA-256 of a file's contents, as hex."""
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        while chunk := handle.read(HASH_CHUNK_BYTES):
            digest.update(chunk)
    return digest.hexdigest()


def input_path(args):
    """The input file named by `--input`, `--input=` or `-i` in `args`."""
    for index, arg in enumerate(args):
        if arg.startswith("--input="):
            return arg.split("=", 1)[1]
        if arg in INPUT_FLAGS and index + 1 < len(args):
            return args[index + 1]
    raise CacheError("no --input FILE in the arguments: only file decodes can be cached")


def input_identity(args):
    """Resolved path, size in bytes and mtime in ns of the input file."""
    path = input_path(args)
    if path == "-":
        raise CacheError("input is stdin: only file decodes can be cached")
    resolved = Path(path).resolve()
    try:
        stat = resolved.stat()
    except OSError as error:
        raise CacheError(f"cannot read input {resolved}: {error}") from error
    return {"path": str(resolved), "size": stat.st_size, "mtime_ns": stat.st_mtime_ns}


def cache_key(binary_sha256, args, identity):
    """The entry's key: a hash over the binary, the arguments and the input."""
    material = json.dumps(
        {"binary_sha256": binary_sha256, "args": list(args), "input": identity},
        sort_keys=True,
    )
    return hashlib.sha256(material.encode()).hexdigest()[:KEY_LENGTH]


def git_describe():
    """`git describe` of the working directory, or None outside a repository."""
    try:
        result = subprocess.run(
            ["git", "describe", "--always", "--dirty"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return None
    return result.stdout.strip() or None


def run_decode(binary, args, directory):
    """Run the binary into `directory`; return (exit code, wall s, user CPU s)."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN).ru_utime
    start = time.monotonic()
    with open(directory / STDOUT_NAME, "wb") as out, open(directory / STDERR_NAME, "wb") as err:
        code = subprocess.run([str(binary), *args], stdout=out, stderr=err, check=False).returncode
    wall = time.monotonic() - start
    user = resource.getrusage(resource.RUSAGE_CHILDREN).ru_utime - before
    return code, wall, user


def stderr_tail(directory, lines=20):
    """The last lines of a run's stderr, for an error message."""
    text = (directory / STDERR_NAME).read_text(errors="replace")
    return "\n".join(text.splitlines()[-lines:])


def fill_entry(binary, binary_sha256, args, identity, entry):
    """Decode into a temporary directory and rename it to `entry`."""
    temporary = entry.parent / f".tmp-{entry.name}-{os.getpid()}"
    temporary.mkdir(parents=True)
    try:
        code, wall, user = run_decode(binary, args, temporary)
        if code != 0:
            raise CacheError(f"decode exited with {code}; nothing cached\n{stderr_tail(temporary)}")
        meta = {
            "args": list(args),
            "binary": str(binary),
            "binary_sha256": binary_sha256,
            "git_describe": git_describe(),
            "cwd": os.getcwd(),
            "input": identity,
            "wall_seconds": round(wall, 3),
            "user_cpu_seconds": round(user, 3),
            "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        }
        (temporary / META_NAME).write_text(json.dumps(meta, indent=2) + "\n")
        if entry.exists():
            return  # Another run filled it first; theirs is identical.
        temporary.rename(entry)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)


def cached_decode(cache, binary, args):
    """Return (entry directory, hit) for a decode, running it on a miss."""
    binary = Path(binary).resolve()
    binary_sha256 = file_sha256(binary)
    identity = input_identity(args)
    entry = Path(cache) / cache_key(binary_sha256, args, identity)
    if (entry / META_NAME).exists():
        return entry, True
    fill_entry(binary, binary_sha256, args, identity, entry)
    return entry, False


def parse_arguments(argv):
    """Split our options from the decode's arguments after `--`."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--cache", default=os.environ.get(CACHE_VARIABLE),
                        help=f"cache directory (default: ${CACHE_VARIABLE})")
    parser.add_argument("--bin", required=True, help="the p25 binary to run")
    parser.add_argument("decode_args", nargs=argparse.REMAINDER,
                        help="-- then the p25 arguments")
    options = parser.parse_args(argv)
    if options.decode_args[:1] == ["--"]:
        options.decode_args = options.decode_args[1:]
    if not options.cache:
        parser.error(f"give --cache DIR or set {CACHE_VARIABLE}")
    if not options.decode_args:
        parser.error("no p25 arguments after --")
    return options


def main(argv=None):
    options = parse_arguments(sys.argv[1:] if argv is None else argv)
    try:
        entry, hit = cached_decode(options.cache, options.bin, options.decode_args)
    except CacheError as error:
        print(f"decode.py: {error}", file=sys.stderr)
        return 1
    print("hit" if hit else "miss: decoded", file=sys.stderr)
    print(entry)
    return 0


if __name__ == "__main__":
    sys.exit(main())
