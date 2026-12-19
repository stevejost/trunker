#!/usr/bin/env python3
"""Score one decode, or compare two, from `p25 ... --json-output --quality`.

Usage:
    tools/score.py RUN [RUN_B] [--weak MHZ,MHZ,...] [--json]

A RUN is a JSONL file or a decode cache entry (a directory holding
stdout.jsonl, see tools/decode.py). For each voice channel it prints the
voice frames and the `channel_quality` figures; then the weak class (the
--weak frequencies), the good class (every other voice channel) and the
control channel; then the totals. With two runs it prints B - A for every
figure and checks that the TSBKs of A are a subsequence of those of B.

Class figures are recomputed from the channel counts: impaired_pct is
(lost + repeated + muted) / frames_expected, phase error is the
symbol-weighted RMS, and SNR is the symbol-weighted mean in dB.

--json prints the same figures as one JSON object instead of text.
Standard library only; see docs/TUNING.md.
"""

import argparse
import collections
import difflib
import json
import math
import sys
from pathlib import Path

# The four channels that sound bad on the rush-hour capture, in MHz.
RUSH_WEAK_MHZ = (851.625, 851.825, 852.7375, 853.1625)
# File inside a decode cache entry holding the JSON lines.
CACHE_STDOUT = "stdout.jsonl"
# Channel counts summed over a class.
COUNT_FIELDS = ("frames_expected", "lost", "repeated", "muted", "ldus_missed", "symbols")
# Figures shown per channel and per class, in order.
FIGURES = ("voice_frames", "frames_expected", "impaired_pct", "ldus_missed",
           "phase_error_rms_deg", "snr_est_db")
# Missing or extra TSBK lines printed as examples.
EXAMPLE_LINES = 5


def jsonl_path(run):
    """The JSONL file of a run given as a file or a cache entry."""
    path = Path(run)
    return path / CACHE_STDOUT if path.is_dir() else path


def megahertz_key(value):
    """A frequency in MHz as whole Hz, so equal channels compare equal."""
    return round(float(value) * 1_000_000)


def channel_name(hz):
    """A frequency in Hz as MHz text without trailing zeros, e.g. 852.7375."""
    return f"{hz / 1e6:.6f}".rstrip("0").rstrip(".")


def is_frequency_field(name):
    """True for fields derived from a channel number through the band plan."""
    return "frequency" in name and name != "base_frequency"


def read_run(run):
    """Voice frames per channel (Hz), channel_quality lines, calls and TSBKs."""
    frames = collections.Counter()
    channels = {}
    calls = 0
    tsbks = []
    lines = 0
    with open(jsonl_path(run)) as handle:
        for number, line in enumerate(handle, start=1):
            value = json.loads(line)
            lines += 1
            kind = value.get("type")
            if kind is None:
                tsbks.append((number, value))
            elif kind == "voice_frame":
                frames[megahertz_key(value["frequency"])] += 1
            elif kind == "call_quality":
                calls += 1
            elif kind == "channel_quality":
                channels[(value.get("role", "voice"), megahertz_key(value["frequency"]))] = value
    return {"frames": frames, "channels": channels, "calls": calls, "tsbks": tsbks, "lines": lines}


def channel_figures(frames, line):
    """The scored figures of one channel. Voice frames are None for the
    control channel; quality figures are None without a quality line."""
    figures = {"voice_frames": frames}
    for name in FIGURES[1:]:
        figures[name] = line.get(name) if line else None
    return figures


def symbol_weighted_mean(lines, figure):
    """The symbol-weighted mean of a figure over the lines that have it,
    or None if none has it."""
    weighted = [(line.get("symbols") or 0, line[figure])
                for line in lines if line.get(figure) is not None]
    symbols = sum(weight for weight, _ in weighted)
    return sum(weight * value for weight, value in weighted) / symbols if symbols else None


def class_figures(members):
    """Figures of a class from (voice frames, channel_quality line) pairs."""
    lines = [line for _, line in members if line]
    counts = {name: sum(line.get(name) or 0 for line in lines) for name in COUNT_FIELDS}
    expected = counts["frames_expected"]
    impaired = counts["lost"] + counts["repeated"] + counts["muted"]
    phase_squares = [{**line, "phase_squared": line["phase_error_rms_deg"] ** 2}
                     for line in lines if line.get("phase_error_rms_deg") is not None]
    phase_power = symbol_weighted_mean(phase_squares, "phase_squared")
    return {
        "channels": len(members),
        "voice_frames": sum(frames or 0 for frames, _ in members),
        "frames_expected": expected,
        "impaired_pct": 100.0 * impaired / expected if expected else None,
        "ldus_missed": counts["ldus_missed"],
        "phase_error_rms_deg": math.sqrt(phase_power) if phase_power is not None else None,
        "snr_est_db": symbol_weighted_mean(lines, "snr_est_db"),
    }


def score(data, weak_mhz):
    """Per-channel, per-class and total figures of one run."""
    weak = {megahertz_key(mhz) for mhz in weak_mhz}
    voice = sorted(set(data["frames"]) | {hz for role, hz in data["channels"] if role == "voice"})
    channels, classes = {}, {"weak": [], "good": [], "control": []}
    for hz in voice:
        line = data["channels"].get(("voice", hz))
        channels[channel_name(hz)] = channel_figures(data["frames"][hz], line)
        classes["weak" if hz in weak else "good"].append((data["frames"][hz], line))
    for (role, hz), line in sorted(data["channels"].items()):
        if role != "voice":
            channels[f"{channel_name(hz)} {role}"] = channel_figures(None, line)
            classes["control"].append((None, line))
    totals = {
        "voice_frames": sum(data["frames"].values()),
        "calls": data["calls"],
        "tsbk_lines": len(data["tsbks"]),
        "lines": data["lines"],
    }
    aggregates = {name: class_figures(members) for name, members in classes.items()}
    return {"channels": channels, "classes": aggregates, "totals": totals}


def difference(a, b):
    """B - A for numbers, None when either side lacks the figure."""
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return b - a
    return None


def deltas(score_a, score_b):
    """B - A for every figure of every channel, class and total."""
    def table(rows_a, rows_b):
        return {
            key: {name: difference(rows_a.get(key, {}).get(name), rows_b.get(key, {}).get(name))
                  for name in (rows_b.get(key) or rows_a.get(key))}
            for key in sorted(set(rows_a) | set(rows_b))
        }
    return {
        "channels": table(score_a["channels"], score_b["channels"]),
        "classes": table(score_a["classes"], score_b["classes"]),
        "totals": {name: score_b["totals"][name] - score_a["totals"][name]
                   for name in score_a["totals"]},
    }


def tsbk_match_key(value):
    """A TSBK's identity without its band-plan frequencies, as JSON text."""
    kept = {name: field for name, field in value.items() if not is_frequency_field(name)}
    return json.dumps(kept, sort_keys=True)


def frequency_change(value_a, value_b):
    """'filled' if B only fills frequencies A left null, 'changed' if any
    other frequency differs, None if they agree."""
    outcome = None
    for name in set(value_a) | set(value_b):
        if not is_frequency_field(name) or value_a.get(name) == value_b.get(name):
            continue
        if value_a.get(name) is not None:
            return "changed"
        outcome = "filled"
    return outcome


def unmatched_tsbks(tsbks_a, tsbks_b):
    """Pairs of A and B in order, plus the A and B lines left over."""
    keys_a = [tsbk_match_key(value) for _, value in tsbks_a]
    keys_b = [tsbk_match_key(value) for _, value in tsbks_b]
    matcher = difflib.SequenceMatcher(None, keys_a, keys_b, autojunk=False)
    pairs, left_a, left_b = [], [], []
    for tag, a_start, a_end, b_start, b_end in matcher.get_opcodes():
        if tag == "equal":
            pairs.extend(zip(tsbks_a[a_start:a_end], tsbks_b[b_start:b_end]))
        else:
            left_a.extend(tsbks_a[a_start:a_end])
            left_b.extend(tsbks_b[b_start:b_end])
    return pairs, left_a, left_b


def superset_check(tsbks_a, tsbks_b):
    """Check that every TSBK of A appears in B, in order.

    A line of A left over is `moved` if the same TSBK is among B's left
    over lines (it is there, out of order) and `missing` if not. A lost
    periodic TSBK also shows as `moved` when an identical copy is left
    over elsewhere, so `moved` fails the check like `missing` and needs
    a look before it is called harmless. Matched lines whose frequencies
    changed other than from null are `changed`.
    """
    pairs, left_a, left_b = unmatched_tsbks(tsbks_a, tsbks_b)
    spare = collections.Counter(tsbk_match_key(value) for _, value in left_b)
    missing, moved = [], []
    for number, value in left_a:
        key = tsbk_match_key(value)
        (moved if spare[key] > 0 else missing).append(number)
        spare[key] -= 1
    outcomes = [(a[0], b[0], frequency_change(a[1], b[1])) for a, b in pairs]
    changed = [(a, b) for a, b, outcome in outcomes if outcome == "changed"]
    filled = sum(1 for _, _, outcome in outcomes if outcome == "filled")
    return {
        "superset": not missing and not moved and not changed,
        "matched": len(pairs),
        "missing": missing,
        "moved": moved,
        "extra": [number for number, _ in left_b],
        "changed": changed,
        "filled": filled,
    }


def compare(data_a, data_b, weak_mhz):
    """Both scores, their deltas and the TSBK superset check."""
    score_a, score_b = score(data_a, weak_mhz), score(data_b, weak_mhz)
    return {
        "a": score_a,
        "b": score_b,
        "delta": deltas(score_a, score_b),
        "tsbk": superset_check(data_a["tsbks"], data_b["tsbks"]),
    }


def cell(value):
    """A figure as table text."""
    if value is None:
        return "-"
    return f"{value:.2f}" if isinstance(value, float) else str(value)


def signed(value):
    """A delta as table text."""
    if value is None:
        return "-"
    return f"{value:+.2f}" if isinstance(value, float) else f"{value:+d}"


def print_table(title, rows_a, rows_b=None, delta=None):
    """One table of figures, with B and B - A columns when comparing."""
    names = [name for name in FIGURES if any(name in row for row in rows_a.values())]
    print(f"\n{title}")
    print(f"{'':16}" + "".join(f"{name:>22}" for name in names))
    keys = list(rows_a) + [key for key in rows_b or {} if key not in rows_a]
    for key in keys:
        row_a = rows_a.get(key, {})
        if rows_b is None:
            text = [cell(row_a.get(name)) for name in names]
        else:
            row_b, row_d = rows_b.get(key, {}), delta.get(key, {})
            text = [f"{cell(row_a.get(name))}>{cell(row_b.get(name))} {signed(row_d.get(name))}"
                    for name in names]
        print(f"{key:16}" + "".join(f"{entry:>22}" for entry in text))


def print_totals(totals_a, totals_b=None):
    """The totals line, or both runs' totals and their difference."""
    for name, value in totals_a.items():
        if totals_b is None:
            print(f"{name:14} {value}")
        else:
            print(f"{name:14} {value} -> {totals_b[name]} ({totals_b[name] - value:+d})")


def print_superset(check):
    """The TSBK superset verdict and examples of what broke it."""
    verdict = "yes" if check["superset"] else "NO"
    print(f"\nTSBKs of A in B, in order: {verdict} (matched {check['matched']}, "
          f"frequencies filled {check['filled']})")
    for name, side in (("missing", "A"), ("moved", "A"), ("extra", "B"), ("changed", "A/B")):
        entries = check[name]
        examples = ", ".join(
            "/".join(map(str, entry)) if isinstance(entry, tuple) else str(entry)
            for entry in entries[:EXAMPLE_LINES]
        )
        print(f"  {name:8} {len(entries):6}  {f'{side} lines {examples}' if entries else ''}")


def print_report(result, comparing):
    """The text report of a score or a comparison."""
    if not comparing:
        print_table("channels (MHz)", result["channels"])
        print_table("classes", result["classes"])
        print()
        print_totals(result["totals"])
        return
    a, b, delta = result["a"], result["b"], result["delta"]
    print("figures are A>B and B - A")
    print_table("channels (MHz)", a["channels"], b["channels"], delta["channels"])
    print_table("classes", a["classes"], b["classes"], delta["classes"])
    print()
    print_totals(a["totals"], b["totals"])
    print_superset(result["tsbk"])


def parse_weak(text):
    """A comma-separated list of MHz values; empty for none."""
    return tuple(float(part) for part in text.split(",") if part.strip())


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("runs", nargs="+", metavar="RUN", help="JSONL file or cache entry")
    parser.add_argument("--weak", type=parse_weak, default=RUSH_WEAK_MHZ,
                        help="weak channels in MHz, comma-separated (default: the RUSH four)")
    parser.add_argument("--json", action="store_true", help="print JSON instead of text")
    options = parser.parse_args(sys.argv[1:] if argv is None else argv)
    if len(options.runs) > 2:
        parser.error("give one run, or two to compare")
    data = [read_run(run) for run in options.runs]
    comparing = len(data) == 2
    result = compare(*data, options.weak) if comparing else score(data[0], options.weak)
    if options.json:
        json.dump(result, sys.stdout, indent=1)
        print()
    else:
        print_report(result, comparing)
    return 0 if not comparing or result["tsbk"]["superset"] else 2


if __name__ == "__main__":
    sys.exit(main())
