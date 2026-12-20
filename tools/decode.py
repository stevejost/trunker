#!/usr/bin/env python3
"""Run a `p25` file decode through a cache, so nobody decodes it twice.

Usage:
    tools/decode.py --cache DIR --bin PATH/TO/p25 -- trunk --input FILE ...

Everything after `--` is passed to the binary unchanged. The decode is
keyed on

- the SHA-256 of the binary (not a git commit, so an uncommitted build
  gets its own entries),
- the exact argument list,
- the input file's resolved path, size and modification time,
- the SHA-256 of every other argument that names a file (a --params,
  --clip, --plan or --clip-set file: editing it is a new decode), and of
  the input's `--record-iq` sidecar (INPUT.json), which the decode reads,
  and
- RUST_LOG and any TRUNKER_* environment variables that are set.

A hit prints the entry's directory and returns at once. A miss runs the
decode in the foreground, writes the entry into a temporary directory and
renames it into place, so a failed or interrupted run leaves no entry.
The binary is hashed again after the decode; if it changed (rebuilt in
place), nothing is cached. Each entry holds stdout.jsonl, stderr.log and
meta.json (arguments, binary hash, `p25 --version`, `git describe` of the
directory decode.py ran in, wall time, user CPU time).

Only stdout and stderr are cached, so a decode that writes files of its
own (--tap-dir, --audio-file, --output-dir, -o) is refused: a hit would
not write them. Standard library only; see docs/TUNING.md.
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
# Appended to the input's name for its `--record-iq` sidecar, which gives
# the decode its centre frequency and passband.
SIDECAR_SUFFIX = ".json"
# Flags that name files the decode writes: such decodes are not cached.
OUTPUT_FLAGS = ("--tap-dir", "--audio-file", "--output-dir", "--output", "-o")
# Environment variables that change what a decode prints.
ENVIRONMENT_NAMES = ("RUST_LOG",)
ENVIRONMENT_PREFIX = "TRUNKER_"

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


def flag_values(args):
    """(flag, value) for every `--flag value`, `--flag=value` and `-f value`."""
    pairs = []
    for index, arg in enumerate(args):
        if arg.startswith("--") and "=" in arg:
            flag, value = arg.split("=", 1)
            pairs.append((flag, value))
        elif arg.startswith("-") and index + 1 < len(args):
            pairs.append((arg, args[index + 1]))
    return pairs


def refuse_outputs(args):
    """Raise CacheError if the decode writes files of its own."""
    for flag, _ in flag_values(args):
        if flag in OUTPUT_FLAGS:
            raise CacheError(f"{flag} writes files a cache hit would not write: not cached")


def argument_files(args):
    """SHA-256 of every argument file other than the input, and of the
    input's sidecar if it has one, by resolved path."""
    files = {}
    for flag, value in flag_values(args):
        path = Path(value)
        if flag not in INPUT_FLAGS and path.is_file():
            files[str(path.resolve())] = file_sha256(path)
    sidecar = Path(input_path(args) + SIDECAR_SUFFIX)
    if sidecar.is_file():
        files[str(sidecar.resolve())] = file_sha256(sidecar)
    return files


def environment():
    """The environment variables that change a decode's output, if set."""
    return {
        name: value
        for name, value in sorted(os.environ.items())
        if name in ENVIRONMENT_NAMES or name.startswith(ENVIRONMENT_PREFIX)
    }


def cache_key(binary_sha256, args, identity, files=None, env=None):
    """The entry's key: a hash over the binary, the arguments, the input,
    the argument files and the environment (the last two only when there
    are any, so older keys stay valid)."""
    material = {"binary_sha256": binary_sha256, "args": list(args), "input": identity}
    if files:
        material["files"] = files
    if env:
        material["environment"] = env
    text = json.dumps(material, sort_keys=True)
    return hashlib.sha256(text.encode()).hexdigest()[:KEY_LENGTH]


def binary_version(binary):
    """`<binary> --version`, or None if it fails."""
    try:
        result = subprocess.run(
            [str(binary), "--version"], capture_output=True, text=True, check=False
        )
    except OSError:
        return None
    return result.stdout.strip() or None if result.returncode == 0 else None


def git_describe():
    """`git describe` of the working directory, or None outside a repository.
    It describes where decode.py ran, not the binary's source."""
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
    """Run the binary into `directory`; return (exit code, resource figures).

    The figures are wall seconds, user and system CPU seconds, and the
    peak resident set in KiB (the largest of decode.py's children so far,
    which is the decode: the other children are tiny).
    """
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    with open(directory / STDOUT_NAME, "wb") as out, open(directory / STDERR_NAME, "wb") as err:
        code = subprocess.run([str(binary), *args], stdout=out, stderr=err, check=False).returncode
    wall = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return code, {
        "wall_seconds": round(wall, 3),
        "user_cpu_seconds": round(after.ru_utime - before.ru_utime, 3),
        "system_cpu_seconds": round(after.ru_stime - before.ru_stime, 3),
        "max_rss_kb": after.ru_maxrss,
    }


def stderr_tail(directory, lines=20):
    """The last lines of a run's stderr, for an error message."""
    text = (directory / STDERR_NAME).read_text(errors="replace")
    return "\n".join(text.splitlines()[-lines:])


def fill_entry(binary, binary_sha256, args, identity, entry):
    """Decode into a temporary directory and rename it to `entry`."""
    temporary = entry.parent / f".tmp-{entry.name}-{os.getpid()}"
    temporary.mkdir(parents=True)
    try:
        code, usage = run_decode(binary, args, temporary)
        if code != 0:
            raise CacheError(f"decode exited with {code}; nothing cached\n{stderr_tail(temporary)}")
        if file_sha256(binary) != binary_sha256:
            raise CacheError(f"{binary} changed during the decode; nothing cached")
        meta = {
            "args": list(args),
            "binary": str(binary),
            "binary_sha256": binary_sha256,
            "binary_version": binary_version(binary),
            "cwd_git_describe": git_describe(),
            "cwd": os.getcwd(),
            "input": identity,
            **usage,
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
    refuse_outputs(args)
    binary = Path(binary).resolve()
    binary_sha256 = file_sha256(binary)
    identity = input_identity(args)
    key = cache_key(binary_sha256, args, identity, argument_files(args), environment())
    entry = Path(cache) / key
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
