#!/usr/bin/env python3
"""Score one decode, or compare two, from `p25 ... --json-output --quality`.

Usage:
    tools/score.py RUN [RUN_B] [--weak MHZ,MHZ,...] [--extends] [--json]

A RUN is a JSONL file or a decode cache entry (a directory holding
stdout.jsonl, see tools/decode.py). For each voice channel it prints the
voice frames and the `channel_quality` figures; then the weak class (the
--weak frequencies), the good class (every other voice channel) and the
control channel; then the totals. With two runs it prints B - A for every
figure, the line kinds only one run has, and checks that the TSBKs of A
are a subsequence of those of B.

--extends matches B's TSBKs to A's on A's keys only, for rounds that add
JSON fields: it reports the keys B adds per message name, and the values
B changes per key, instead of failing every extended line.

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
# Distinct values kept as examples of an added key or a changed value.
EXAMPLE_VALUES = 3
# Longest example value printed, in characters.
EXAMPLE_WIDTH = 40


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


# Keys whose values may be kept as examples: message identity, system and
# site, talkgroups, channels and frequencies, times, call flags and
# quality figures. Any other key may carry a unit address (`source`,
# `target`, `call_target`, `unit`, `arguments`, DENY_RSP's `additional`)
# or a raw payload that can embed one (`data` of UNKNOWN and PROTECTED
# lines, `lc_data`), so its values are never kept (CLAUDE.md privacy
# rules). Add a key here only if it can never hold a unit address.
SHOWN_KEYS = frozenset((
    "type", "name", "opcode", "manufacturer_id", "last_block", "role",
    "nac", "wacn", "system_id", "rfss_id", "site_id",
    "talkgroup", "talkgroup_a", "talkgroup_b", "talkgroups", "group", "announcement_group",
    "supergroup", "supergroup_a", "supergroup_b", "members", "patched_talkgroups",
    "channel", "channel_1", "channel_2", "channel_a", "channel_b", "transmit_channel",
    "receive_channel", "identifier", "channel_type", "slots_per_carrier", "channel_spacing",
    "transmit_offset", "bandwidth", "service_class", "service_class_1", "service_class_2",
    "stream_seconds", "system_time", "system_time_unreliable", "flags",
    "service_options", "grant_options", "emergency", "emergency_alarm", "encrypted",
    "priority", "algorithm", "service_type", "reason", "response", "lc_opcode",
    "frames_expected", "lost", "repeated", "muted", "ldus_missed", "symbols", "errors",
    "corrected", "clean", "silence", "fill", "source_erasure", "sync_losses", "calls",
))
# Suffixes of quality and time figures, whose values may be kept too.
SHOWN_SUFFIXES = ("_pct", "_db", "_dbfs", "_deg", "_hz", "_ppm", "_us", "_minutes")


def shows_values(name):
    """True for keys whose values may be kept as examples: SHOWN_KEYS,
    frequencies and figures with a SHOWN_SUFFIXES unit."""
    return name in SHOWN_KEYS or "frequency" in name or name.endswith(SHOWN_SUFFIXES)


def add_example(examples, value):
    """Keep a value as an example if there is room and it is new."""
    if len(examples) < EXAMPLE_VALUES and value not in examples:
        examples.append(value)


def line_kind(value):
    """A line's kind: its `type`, or its message name for a TSBK."""
    kind = value.get("type")
    return kind if kind is not None else value.get("name", "tsbk")


def note_kind(kinds, value):
    """Count a line under its kind, with every key and a few of its values."""
    entry = kinds.setdefault(line_kind(value), {"lines": 0, "keys": {}})
    entry["lines"] += 1
    for name, field in value.items():
        key = entry["keys"].setdefault(name, {"lines": 0, "examples": []})
        key["lines"] += 1
        if shows_values(name):
            add_example(key["examples"], field)


def read_run(run):
    """Voice frames per channel (Hz), channel_quality lines, calls, TSBKs
    and the line kinds with their keys."""
    frames = collections.Counter()
    channels = {}
    calls = 0
    tsbks = []
    kinds = {}
    lines = 0
    with open(jsonl_path(run)) as handle:
        for number, line in enumerate(handle, start=1):
            value = json.loads(line)
            lines += 1
            note_kind(kinds, value)
            kind = value.get("type")
            if kind is None:
                tsbks.append((number, value))
            elif kind == "voice_frame":
                frames[megahertz_key(value["frequency"])] += 1
            elif kind == "call_quality":
                calls += 1
            elif kind == "channel_quality":
                channels[(value.get("role", "voice"), megahertz_key(value["frequency"]))] = value
    return {"frames": frames, "channels": channels, "calls": calls, "tsbks": tsbks,
            "kinds": kinds, "lines": lines}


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


def tsbk_match_key(value, keys=None):
    """A TSBK's identity on the given keys (all if None) without its
    band-plan frequencies, as JSON text."""
    kept = {name: field for name, field in value.items()
            if (keys is None or name in keys) and not is_frequency_field(name)}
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


def matched_chunks(tsbks_a, tsbks_b, key_b=tsbk_match_key):
    """Pairs of A and B matched in order, and the unmatched (A lines,
    B lines) chunks between them. B's lines are keyed by key_b."""
    keys_a = [tsbk_match_key(value) for _, value in tsbks_a]
    keys_b = [key_b(value) for _, value in tsbks_b]
    matcher = difflib.SequenceMatcher(None, keys_a, keys_b, autojunk=False)
    pairs, chunks = [], []
    for tag, a_start, a_end, b_start, b_end in matcher.get_opcodes():
        if tag == "equal":
            pairs.extend(zip(tsbks_a[a_start:a_end], tsbks_b[b_start:b_end]))
        else:
            chunks.append((tsbks_a[a_start:a_end], tsbks_b[b_start:b_end]))
    return pairs, chunks


def unmatched_tsbks(tsbks_a, tsbks_b):
    """Pairs of A and B in order, plus the A and B lines left over."""
    pairs, chunks = matched_chunks(tsbks_a, tsbks_b)
    left_a = [line for chunk_a, _ in chunks for line in chunk_a]
    left_b = [line for _, chunk_b in chunks for line in chunk_b]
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


def keys_by_name(tsbks):
    """Every key used by each message name."""
    keys = collections.defaultdict(set)
    for _, value in tsbks:
        keys[value.get("name")].update(value)
    return keys


def moved_lines(chunks, key_b):
    """A's unmatched lines whose key is among B's unmatched lines (they
    are in B, out of order), and the B lines they take, one each."""
    spare = collections.defaultdict(collections.deque)
    for _, chunk_b in chunks:
        for number, value in chunk_b:
            spare[key_b(value)].append(number)
    moved, taken = [], set()
    for chunk_a, _ in chunks:
        for number, value in chunk_a:
            if spare[key_b(value)]:
                taken.add(spare[key_b(value)].popleft())
                moved.append(number)
    return moved, taken


def pair_by_name(chunks, key_b):
    """Within each unmatched chunk, pair A's lines with B's lines of the
    same message name, in order. A line whose key is among B's unmatched
    lines is `moved`, and takes that B line; one with no partner is
    `missing`; B's lines left are `extra`."""
    moved, taken = moved_lines(chunks, key_b)
    moved_set = set(moved)
    pairs, missing, extra = [], [], []
    for chunk_a, chunk_b in chunks:
        waiting = collections.defaultdict(collections.deque)
        for line in chunk_b:
            if line[0] not in taken:
                waiting[line[1].get("name")].append(line)
        for number, value in chunk_a:
            if number in moved_set:
                continue
            if waiting[value.get("name")]:
                pairs.append(((number, value), waiting[value.get("name")].popleft()))
            else:
                missing.append(number)
        extra.extend(number for queue in waiting.values() for number, _ in queue)
    return pairs, missing, moved, sorted(extra)


def value_changes(value_a, value_b):
    """A's keys whose value B changed, as {key: [A value, B value]}
    ("(absent)" when B dropped the key), and whether B filled a band-plan
    frequency that A left null."""
    changed, filled = {}, False
    for name, field in value_a.items():
        if name in value_b and value_b[name] == field:
            continue
        if is_frequency_field(name) and field is None and name in value_b:
            filled = True
        else:
            changed[name] = [field, value_b.get(name, "(absent)")]
    return changed, filled


def note_changes(changed_values, name, changed):
    """Count a line's changed values per message name and key."""
    for key, values in changed.items():
        entry = changed_values.setdefault(name, {}).setdefault(key, {"lines": 0, "examples": []})
        entry["lines"] += 1
        if shows_values(key):
            add_example(entry["examples"], values)


def extends_check(tsbks_a, tsbks_b):
    """Check that every TSBK of A appears in B, in order, on A's keys.

    B's lines are matched on the keys A uses for the same message name, so
    keys B adds do not count. Unmatched lines of the same name are paired
    in order within each gap; their differing values are `changed`, and
    are counted per key in `changed_values`.
    """
    keys = keys_by_name(tsbks_a)

    def key_b(value):
        return tsbk_match_key(value, keys.get(value.get("name")))

    pairs, chunks = matched_chunks(tsbks_a, tsbks_b, key_b)
    paired, missing, moved, extra = pair_by_name(chunks, key_b)
    changed, changed_values, filled = [], {}, 0
    for (number_a, value_a), (number_b, value_b) in pairs + paired:
        line_changes, line_filled = value_changes(value_a, value_b)
        filled += line_filled
        if line_changes:
            changed.append((number_a, number_b))
            note_changes(changed_values, value_a.get("name"), line_changes)
    return {
        "superset": not missing and not moved and not changed,
        "matched": len(pairs) + len(paired),
        "missing": missing,
        "moved": moved,
        "extra": extra,
        "changed": sorted(changed),
        "filled": filled,
        "changed_values": changed_values,
    }


def line_kinds(kinds_a, kinds_b):
    """Line kinds (types, or message names of TSBKs) that only one run has,
    with their line counts."""
    return {
        "added": {kind: entry["lines"] for kind, entry in sorted(kinds_b.items())
                  if kind not in kinds_a},
        "removed": {kind: entry["lines"] for kind, entry in sorted(kinds_a.items())
                    if kind not in kinds_b},
    }


def added_keys(kinds_a, kinds_b):
    """Keys B's lines carry that A's lines of the same kind never do, with
    the number of B lines carrying each and a few example values."""
    added = {}
    for kind, entry in sorted(kinds_b.items()):
        if kind not in kinds_a:
            continue
        new = {name: key for name, key in sorted(entry["keys"].items())
               if name not in kinds_a[kind]["keys"]}
        if new:
            added[kind] = new
    return added


def compare(data_a, data_b, weak_mhz, extends=False):
    """Both scores, their deltas, the line kinds only one run has and the
    TSBK check: the plain superset check, or the --extends one with the
    keys B adds."""
    score_a, score_b = score(data_a, weak_mhz), score(data_b, weak_mhz)
    result = {
        "a": score_a,
        "b": score_b,
        "delta": deltas(score_a, score_b),
        "kinds": line_kinds(data_a["kinds"], data_b["kinds"]),
    }
    if extends:
        result["tsbk"] = extends_check(data_a["tsbks"], data_b["tsbks"])
        result["added_keys"] = added_keys(data_a["kinds"], data_b["kinds"])
    else:
        result["tsbk"] = superset_check(data_a["tsbks"], data_b["tsbks"])
    return result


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


def example_text(value):
    """An example value as compact JSON, cut to EXAMPLE_WIDTH characters."""
    text = json.dumps(value, separators=(",", ":"))
    return text if len(text) <= EXAMPLE_WIDTH else text[:EXAMPLE_WIDTH - 3] + "..."


def examples_text(key, examples, show):
    """A key's examples as text, each shown by `show`; values of keys
    not in SHOWN_KEYS are never kept, so none are shown for them."""
    if not shows_values(key):
        return "(values not shown)"
    return "e.g. " + ", ".join(show(example) for example in examples)


def change_text(values):
    """A changed value as `A -> B`."""
    return " -> ".join(example_text(value) for value in values)


def print_superset(check, extends):
    """The TSBK verdict and examples of what broke it."""
    verdict = "yes" if check["superset"] else "NO"
    keys = " on A's keys" if extends else ""
    print(f"\nTSBKs of A in B{keys}, in order: {verdict} (matched {check['matched']}, "
          f"frequencies filled {check['filled']})")
    for name, side in (("missing", "A"), ("moved", "A"), ("extra", "B"), ("changed", "A/B")):
        entries = check[name]
        examples = ", ".join(
            "/".join(map(str, entry)) if isinstance(entry, tuple) else str(entry)
            for entry in entries[:EXAMPLE_LINES]
        )
        print(f"  {name:8} {len(entries):6}  {f'{side} lines {examples}' if entries else ''}")
    if extends:
        print_keyed("values changed, A -> B (line counts)", check["changed_values"], change_text)


def print_keyed(title, table, show):
    """Per kind and key, a line count and examples each shown by `show`."""
    print(f"{title}:{'' if table else ' none'}")
    for kind, keys in table.items():
        for name, entry in keys.items():
            print(f"  {f'{kind}.{name}':32} {entry['lines']:6}  "
                  f"{examples_text(name, entry['examples'], show)}")


def print_kinds(kinds):
    """The line kinds that only one run has, with their line counts."""
    for side, run in (("added", "B"), ("removed", "A")):
        entries = ", ".join(f"{kind} {count}" for kind, count in kinds[side].items())
        print(f"line kinds only in {run}: {entries or 'none'}")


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
    print_kinds(result["kinds"])
    extends = "added_keys" in result
    if extends:
        print_keyed("keys added by B (B line counts)", result["added_keys"], example_text)
    print_superset(result["tsbk"], extends)


def parse_weak(text):
    """A comma-separated list of MHz values; empty for none."""
    return tuple(float(part) for part in text.split(",") if part.strip())


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("runs", nargs="+", metavar="RUN", help="JSONL file or cache entry")
    parser.add_argument("--weak", type=parse_weak, default=RUSH_WEAK_MHZ,
                        help="weak channels in MHz, comma-separated (default: the RUSH four)")
    parser.add_argument("--extends", action="store_true",
                        help="match B's TSBKs to A's on A's keys only, and report "
                             "the keys B adds and the values it changes")
    parser.add_argument("--json", action="store_true", help="print JSON instead of text")
    options = parser.parse_args(sys.argv[1:] if argv is None else argv)
    if len(options.runs) > 2:
        parser.error("give one run, or two to compare")
    if options.extends and len(options.runs) != 2:
        parser.error("--extends compares two runs")
    data = [read_run(run) for run in options.runs]
    comparing = len(data) == 2
    if comparing:
        result = compare(*data, options.weak, options.extends)
    else:
        result = score(data[0], options.weak)
    if options.json:
        json.dump(result, sys.stdout, indent=1)
        print()
    else:
        print_report(result, comparing)
    return 0 if not comparing or result["tsbk"]["superset"] else 2


if __name__ == "__main__":
    sys.exit(main())
