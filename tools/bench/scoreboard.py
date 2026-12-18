#!/usr/bin/env python3
"""Score normalised decoder outputs against each other (#160).

Reads <in-dir>/<decoder>_<recording>.jsonl (the format is in normalized.py)
and writes, per recording, <out-dir>/<recording>.md and .json, plus
<out-dir>/summary.md with the headline figures of every recording.

Sections (definitions in docs/BENCHMARK.md):
  cost          CPU, wall time, memory, CPU per decoded channel
  control       TSBK counts, the in-order superset check against trunker,
                and the messages only one decoder found
  voice         LDUs per frequency, IMBE codeword quality
  calls         calls, and their talkgroup and source against trunker's
  transmissions grant-to-first-voice latency and first-LDU loss

Clocks: every decoder decodes SYNC_BCST, which carries the system time.
Each decoder's offset from it (the median of system time minus t) puts all
of them on one clock, that of a decoder with sample-position times if there
is one. Each decoder's time error is then measured on the TSBKs it shares
with that reference decoder.

Examples of messages print the message name and its talkgroup and channel
fields only: unit IDs and undecoded octets never reach a scoreboard
(CLAUDE.md: synthetic unit IDs only in docs).

Python 3 standard library only. Deterministic: the same inputs give
byte-identical outputs.
"""

import argparse
import bisect
import collections
import difflib
import json
import math
import os
import statistics
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import normalized  # noqa: E402

REFERENCE = "trunker"
DECODER_ORDER = ["trunker", "op25", "sdrtrunk", "dsd-fme"]
# Two decoders' copies of one TSBK, off the shared clock by at most this.
SAME_MESSAGE_S = 0.5
# Grants for one (frequency, talkgroup, source) this close are one transmission.
GRANT_MERGE_S = 2.0
# A transmission's first LDU must end within this long after its grant.
FIRST_VOICE_WINDOW_S = 2.0
# A grant is a new transmission only if its channel was quiet this long
# before it (two LDUs), for every decoder.
QUIET_BEFORE_GRANT_S = 0.36
# A first LDU counts as lost when it ends at least an LDU after the
# earliest any decoder recovered, less this allowance for timestamp jitter.
LOSS_JITTER_S = 0.045
# Gaps longer than this restart a channel's BABA error rate (new transmission).
STREAM_GAP_S = 1.0
# Calls overlap if they share a frequency and their spans, widened by this.
CALL_SLACK_S = 0.5
EXAMPLES = 5
# Fields shown in examples; anything else (unit IDs, raw octets) is left out.
SHOWN_FIELDS = ("talkgroup", "talkgroup_a", "talkgroup_b", "supergroup", "supergroup_a", "supergroup_b",
                "group", "announcement_group", "channel", "channel_a", "channel_b", "transmit_channel",
                "identifier", "rfss_id", "site_id", "system_id", "microslot")


# ------------------------------------------------------------------ loading

def decoder_rank(name):
    return (DECODER_ORDER.index(name) if name in DECODER_ORDER else len(DECODER_ORDER), name)


def load_dir(in_dir):
    """{recording: {decoder: objects}} from <decoder>_<recording>.jsonl files."""
    out = collections.defaultdict(dict)
    for name in sorted(os.listdir(in_dir)):
        if not name.endswith(".jsonl") or "_" not in name:
            continue
        objects = normalized.read_jsonl(os.path.join(in_dir, name))
        if not objects or objects[0].get("kind") != "run":
            continue
        recording = name[:-len(".jsonl")].rsplit("_", 1)[1]
        out[recording][objects[0]["decoder"]] = objects
    return out


class Run:
    """One decoder's output for one recording, on the shared clock."""

    def __init__(self, objects):
        self.run = objects[0]
        self.name = self.run["decoder"]
        self.tsbks = [o for o in objects if o["kind"] == "tsbk"]
        self.voice = sorted((o for o in objects if o["kind"] == "voice"), key=lambda o: (o["t"], o["freq_hz"]))
        self.calls = [o for o in objects if o["kind"] == "call"]
        self.keys = [normalized.tsbk_key(o) for o in self.tsbks]
        self.parts = [normalized.tsbk_parts(o) for o in self.tsbks]
        self.offset = clock_offset(self.tsbks, self.parts)
        self.shift = 0.0

    def align(self, shift):
        """Move every time by `shift` seconds."""
        self.shift = shift
        for o in self.tsbks + self.voice:
            if o.get("t") is not None:
                o["t"] = round(o["t"] + shift, 4)
        for o in self.calls:
            for k in ("start", "end"):
                if o.get(k) is not None:
                    o[k] = round(o[k] + shift, 4)


def clock_offset(tsbks, parts):
    """Median of (system time - t) over SYNC_BCSTs, or None without any."""
    diffs = []
    for record, p in zip(tsbks, parts):
        system = normalized.sync_seconds(p)
        if system is not None and record.get("t") is not None:
            diffs.append(system - record["t"])
    return statistics.median(diffs) if diffs else None


def align_clocks(runs):
    """Shift every run onto the clock of the reference: a sample-clock run
    if there is one, else trunker, else the first. Returns its name."""
    timed = [r for r in runs if r.offset is not None]
    if not timed:
        return None
    sample = [r for r in timed if r.run.get("clock") == "sample"]
    ref = (sample or [r for r in timed if r.name == REFERENCE] or timed)[0]
    for r in timed:
        r.align(r.offset - ref.offset)
    return ref.name


# ------------------------------------------------------------------ helpers

def percentile(values, q):
    """Nearest-rank percentile of `values` (None when empty)."""
    if not values:
        return None
    ordered = sorted(values)
    return ordered[max(0, math.ceil(q / 100 * len(ordered)) - 1)]


def pct(part, whole):
    return round(100.0 * part / whole, 2) if whole else None


def rounded(value, digits=3):
    return None if value is None else round(value, digits)


def recording_seconds(runs, manifest_seconds):
    if manifest_seconds:
        return manifest_seconds
    last = [o.get("t") or 0.0 for r in runs for o in r.tsbks + r.voice]
    return max(last) if last else None


# ------------------------------------------------------------------ cost

def cost(runs, seconds):
    rows = []
    for r in runs:
        user, system = r.run.get("cpu_user_s"), r.run.get("cpu_sys_s")
        cpu = None if user is None else user + (system or 0.0)
        channels = 1 + len({v["freq_hz"] for v in r.voice})
        rows.append({
            "decoder": r.name, "version": r.run.get("version"),
            "cpu_user_s": rounded(user, 2), "cpu_sys_s": rounded(system, 2), "cpu_s": rounded(cpu, 2),
            "cpu_sys_known": system is not None,
            "cores": rounded(cpu / seconds, 3) if cpu is not None and seconds else None,
            "realtime_x_one_core": rounded(seconds / cpu, 1) if cpu and seconds else None,
            "channels": channels,
            "cpu_s_per_channel": rounded(cpu / channels, 2) if cpu is not None else None,
            "wall_s": rounded(r.run.get("wall_s"), 2),
            "max_rss_mb": rounded(r.run["max_rss_kb"] / 1024, 0) if r.run.get("max_rss_kb") else None,
            "clock": r.run.get("clock"), "clock_shift_s": rounded(r.shift, 3),
        })
    return rows


# ------------------------------------------------------------------ control channel

def matched_pairs(keys_a, keys_b):
    """(index in a, index in b) of a longest in-order matching of two key lists."""
    matcher = difflib.SequenceMatcher(None, keys_a, keys_b, autojunk=False)
    pairs = []
    for block in matcher.get_matching_blocks():
        pairs.extend((block.a + k, block.b + k) for k in range(block.size))
    return pairs


def example(run, index):
    """A message shown without unit IDs or raw octets."""
    mfid, opcode, _, fields = run.parts[index]
    shown = {k: fields[k] for k in SHOWN_FIELDS if k in fields}
    return {"t": run.tsbks[index].get("t"), "mfid": mfid, "opcode": opcode,
            "name": normalized.message_name(mfid, opcode), "fields": shown}


def time_errors(runs, pairs_by_name, clock_name):
    """{decoder: 90th percentile of |t - reference t|} over the TSBKs it
    shares with the clock reference, matched through trunker's."""
    ref = runs[0]
    if clock_name == ref.name:
        ref_times = {a: ref.tsbks[a]["t"] for a in range(len(ref.tsbks))}
    elif clock_name in pairs_by_name:
        other = next(r for r in runs if r.name == clock_name)
        ref_times = {a: other.tsbks[b]["t"] for a, b in pairs_by_name[clock_name]}
    else:
        return {}
    out = {ref.name: percentile([abs(ref.tsbks[a]["t"] - t) for a, t in ref_times.items()], 90)}
    for r in runs[1:]:
        out[r.name] = percentile([abs(r.tsbks[b]["t"] - ref_times[a])
                                  for a, b in pairs_by_name[r.name] if a in ref_times], 90)
    return out


def only_found_by(runs, pairs_by_name):
    """For each decoder, the indices of TSBKs no other decoder found.

    trunker is the hub: a competitor's TSBK matched to trunker's is shared.
    Competitor TSBKs left over are shared if another competitor has one with
    the same key within SAME_MESSAGE_S on the shared clock."""
    ref = runs[0]
    matched_ref = set()
    leftovers = {}
    for r in runs[1:]:
        pairs = pairs_by_name[r.name]
        matched_ref.update(a for a, _ in pairs)
        taken = {b for _, b in pairs}
        leftovers[r.name] = [i for i in range(len(r.tsbks)) if i not in taken]
    only = {ref.name: [i for i in range(len(ref.tsbks)) if i not in matched_ref]}
    index = collections.defaultdict(list)  # key -> [(t, decoder)]
    for r in runs[1:]:
        for i in leftovers[r.name]:
            index[r.keys[i]].append((r.tsbks[i].get("t") or 0.0, r.name))
    for r in runs[1:]:
        only[r.name] = [
            i for i in leftovers[r.name]
            if not any(name != r.name and abs(t - (r.tsbks[i].get("t") or 0.0)) <= SAME_MESSAGE_S
                       for t, name in index[r.keys[i]])
        ]
    return only


def control(runs, clock_name):
    ref = runs[0]
    pairs_by_name = {r.name: matched_pairs(ref.keys, r.keys) for r in runs[1:]}
    only = only_found_by(runs, pairs_by_name)
    errors = time_errors(runs, pairs_by_name, clock_name)
    rows = []
    for r in runs:
        row = {"decoder": r.name, "tsbks": len(r.tsbks), "only_this_decoder": len(only[r.name]),
               "time_error_p90_s": rounded(errors.get(r.name), 3),
               "only_examples": [example(r, i) for i in only[r.name][:EXAMPLES]],
               "only_by_message": dict(sorted(collections.Counter(
                   example(r, i)["name"] for i in only[r.name]).items()))}
        if r is not ref:
            pairs = pairs_by_name[r.name]
            row["in_trunker_in_order"] = len(pairs)
            row["missing_from_trunker"] = len(r.tsbks) - len(pairs)
            row["trunker_superset"] = len(pairs) == len(r.tsbks)
            row["trunker_only_vs_this"] = len(ref.tsbks) - len(pairs)
        rows.append(row)
    return rows


# ------------------------------------------------------------------ voice

def stream_impaired(voice):
    """Impaired flags per codeword of every LDU, each frequency's codewords
    taken in time order as one BABA error-rate stream (restarted after a gap
    of STREAM_GAP_S). Returns {id(ldu): [flags]}."""
    flags, state = {}, {}
    for ldu in voice:
        errors = ldu.get("imbe_errors")
        if not errors:
            continue
        rate, last = state.get(ldu["freq_hz"], (0.0, None))
        if last is None or ldu["t"] - last > STREAM_GAP_S:
            rate = 0.0
        flags[id(ldu)], rate = normalized.impaired_flags(errors, rate)
        state[ldu["freq_hz"]] = (rate, ldu["t"])
    return flags


def voice(runs):
    with_voice = [r for r in runs if r.voice]
    if len(with_voice) < 2:
        return None
    freqs = sorted({v["freq_hz"] for r in with_voice for v in r.voice})
    per_freq = [{"freq_mhz": f / 1e6, **{r.name: sum(1 for v in r.voice if v["freq_hz"] == f and v.get("imbe_errors"))
                                         for r in with_voice}} for f in freqs]
    quality = []
    for r in with_voice:
        flags = stream_impaired(r.voice)
        errors = [e for v in r.voice for e in (v.get("imbe_errors") or [])]
        impaired = sum(sum(f) for f in flags.values())
        quality.append({
            "decoder": r.name, "ldus": sum(1 for v in r.voice if v.get("imbe_errors")),
            "partial_ldus": sum(1 for v in r.voice if not v.get("imbe_errors")),
            "codewords": len(errors), "clean_pct": pct(sum(1 for e in errors if e == 0), len(errors)),
            "mean_corrected_bits": rounded(statistics.fmean(errors), 3) if errors else None,
            "impaired_pct": pct(impaired, len(errors)), "frequencies": len({v["freq_hz"] for v in r.voice}),
        })
    return {"decoders": [r.name for r in with_voice], "per_frequency": per_freq, "quality": quality}


# ------------------------------------------------------------------ calls

def overlapping(call, others):
    """The calls of `others` on the same frequency whose spans overlap."""
    s, e = call["start"], call.get("end") or call["start"]
    return [o for o in others if o["freq_hz"] == call["freq_hz"]
            and o["start"] - CALL_SLACK_S <= e and s <= (o.get("end") or o["start"]) + CALL_SLACK_S]


def calls(runs):
    ref = runs[0]
    with_calls = [r for r in runs if r.calls]
    if len(with_calls) < 2 or not ref.calls:
        return None
    rows = []
    for r in with_calls:
        row = {"decoder": r.name, "calls": len(r.calls),
               "with_talkgroup": sum(1 for c in r.calls if c.get("talkgroup") is not None),
               "with_source": sum(1 for c in r.calls if c.get("source") is not None),
               "encrypted": sum(1 for c in r.calls if c.get("encrypted"))}
        if r is not ref:
            matched = [(c, overlapping(c, ref.calls)) for c in r.calls]
            matched = [(c, m) for c, m in matched if m]
            tg = sum(1 for c, m in matched if c.get("talkgroup") in {o.get("talkgroup") for o in m})
            both = [(c, m) for c, m in matched if c.get("source") is not None
                    and any(o.get("source") is not None for o in m)]
            src = sum(1 for c, m in both if c["source"] in {o.get("source") for o in m})
            row.update({"overlap_trunker_call": len(matched), "talkgroup_agrees_pct": pct(tg, len(matched)),
                        "source_both_known": len(both), "source_agrees_pct": pct(src, len(both))})
        rows.append(row)
    return rows


# ------------------------------------------------------------------ transmissions

def grants(runs):
    """Transmissions from every decoder's grants: (t, freq_hz, talkgroup)."""
    plan = {}
    for r in runs:
        plan.update(normalized.channel_plan(r.tsbks))
    seen = []
    for r in runs:
        for record, parts in zip(r.tsbks, r.parts):
            grant = normalized.voice_grant(parts)
            if grant is None or record.get("t") is None:
                continue
            freq = normalized.channel_hz(plan, grant[0])
            if freq is not None:
                seen.append((record["t"], freq, grant[1], grant[2]))
    seen.sort()
    out, last = [], {}
    for t, freq, talkgroup, source in seen:
        key = (freq, talkgroup, source)
        if key in last and t - last[key] <= GRANT_MERGE_S:
            last[key] = t
            continue
        last[key] = t
        out.append((t, freq, talkgroup))
    return out


class VoiceIndex:
    """Each run's LDU end times per frequency, for range queries."""

    def __init__(self, run):
        self.by_freq = collections.defaultdict(list)
        for v in run.voice:
            self.by_freq[v["freq_hz"]].append(v)
        self.times = {f: [v["t"] for v in vs] for f, vs in self.by_freq.items()}

    def first_after(self, freq, start, end):
        times = self.times.get(freq, [])
        i = bisect.bisect_right(times, start)
        return self.by_freq[freq][i] if i < len(times) and times[i] <= end else None

    def any_between(self, freq, start, end):
        return self.first_after(freq, start, end) is not None


def first_ldu_impaired(ldu):
    errors = ldu.get("imbe_errors")
    return bool(errors) and any(normalized.impaired_flags(errors)[0])


def transmissions(runs):
    with_voice = [r for r in runs if r.voice]
    if len(with_voice) < 2:
        return None
    index = {r.name: VoiceIndex(r) for r in with_voice}
    heard, busy = [], 0
    for t, freq, talkgroup in grants(runs):
        if any(i.any_between(freq, t - QUIET_BEFORE_GRANT_S, t) for i in index.values()):
            busy += 1
            continue
        firsts = {name: i.first_after(freq, t, t + FIRST_VOICE_WINDOW_S) for name, i in index.items()}
        if any(firsts.values()):
            heard.append((t, firsts))
    rows = []
    for r in with_voice:
        latency, late, impaired, missed, lost = [], 0, 0, 0, 0
        for t, firsts in heard:
            ldu = firsts[r.name]
            if ldu is None:
                missed += 1
                continue
            earliest = min(v["t"] for v in firsts.values() if v)
            latency.append(ldu["t"] - t)
            is_late = (ldu["t"] - earliest + LOSS_JITTER_S) >= normalized.LDU_S
            is_impaired = first_ldu_impaired(ldu)
            late += is_late
            impaired += is_impaired
            lost += is_late or is_impaired
        rows.append({"decoder": r.name, "transmissions": len(heard), "captured": len(heard) - missed,
                     "captured_pct": pct(len(heard) - missed, len(heard)),
                     "latency_median_s": rounded(statistics.median(latency)) if latency else None,
                     "latency_p90_s": rounded(percentile(latency, 90)),
                     "first_ldu_late_pct": pct(late, len(heard) - missed),
                     "first_ldu_impaired_pct": pct(impaired, len(heard) - missed),
                     "first_ldu_lost_pct": pct(missed + lost, len(heard))})
    return {"transmissions": len(heard), "grants_on_busy_channel": busy, "decoders": rows}


# ------------------------------------------------------------------ scoreboard

def score(recording, objects_by_decoder, seconds=None):
    names = sorted(objects_by_decoder, key=decoder_rank)
    runs = [Run(objects_by_decoder[n]) for n in names]
    reference_clock = align_clocks(runs)
    seconds = recording_seconds(runs, seconds)
    return {
        "recording": recording, "recording_s": rounded(seconds, 2), "decoders": names,
        "clock_reference": reference_clock,
        "cost": cost(runs, seconds),
        "control": control(runs, reference_clock) if runs[0].name == REFERENCE else None,
        "voice": voice(runs),
        "calls": calls(runs) if runs[0].name == REFERENCE else None,
        "transmissions": transmissions(runs),
    }


def cell(value):
    if value is None:
        return "-"
    if isinstance(value, bool):
        return "yes" if value else "no"
    if isinstance(value, float):
        return f"{value:g}"
    return str(value)


def table(rows, columns):
    """Markdown table of `rows` (dicts) with (title, key) columns."""
    out = ["| " + " | ".join(title for title, _ in columns) + " |",
           "|" + "|".join("---" for _ in columns) + "|"]
    for row in rows:
        out.append("| " + " | ".join(cell(row.get(key)) for _, key in columns) + " |")
    return out


def markdown(board):
    md = [f"# Scoreboard: {board['recording'].upper()}", "",
          f"Recording {cell(board['recording_s'])} s. Decoders: {', '.join(board['decoders'])}. "
          f"Times on the clock of {cell(board['clock_reference'])} (see docs/BENCHMARK.md).", "",
          "## Cost", ""]
    md += table(board["cost"], [("Decoder", "decoder"), ("Version", "version"), ("CPU user s", "cpu_user_s"),
                                ("CPU sys s", "cpu_sys_s"), ("Cores used", "cores"),
                                ("x real time, one core", "realtime_x_one_core"), ("Channels", "channels"),
                                ("CPU s per channel", "cpu_s_per_channel"), ("Wall s", "wall_s"),
                                ("Max RSS MB", "max_rss_mb"), ("Clock", "clock")])
    if board["control"]:
        md += ["", "## Control channel", ""]
        md += table(board["control"], [("Decoder", "decoder"), ("CRC-valid TSBKs", "tsbks"),
                                       ("Found in trunker, in order", "in_trunker_in_order"),
                                       ("Not in trunker", "missing_from_trunker"),
                                       ("trunker has them all", "trunker_superset"),
                                       ("trunker has, this lacks", "trunker_only_vs_this"),
                                       ("Only this decoder", "only_this_decoder"),
                                       (f"Time vs {board['clock_reference']}, p90 s", "time_error_p90_s")])
        for row in board["control"]:
            if row["only_this_decoder"]:
                md += ["", f"Only {row['decoder']} ({row['only_this_decoder']}): "
                       + ", ".join(f"{k} {v}" for k, v in row["only_by_message"].items()) + ". Examples:", ""]
                md += [f"- t {cell(e['t'])} s: {e['name']} "
                       + " ".join(f"{k}={cell(v)}" for k, v in e["fields"].items()) for e in row["only_examples"]]
    if board["voice"]:
        v = board["voice"]
        md += ["", "## Voice", ""]
        md += table(v["quality"], [("Decoder", "decoder"), ("LDUs", "ldus"), ("Partial LDUs", "partial_ldus"),
                                   ("Frequencies", "frequencies"),
                                   ("IMBE codewords", "codewords"), ("Clean %", "clean_pct"),
                                   ("Mean corrected bits", "mean_corrected_bits"), ("Impaired %", "impaired_pct")])
        md += ["", "Complete LDUs per frequency:", ""]
        md += table(v["per_frequency"], [("MHz", "freq_mhz")] + [(n, n) for n in v["decoders"]])
    if board["calls"]:
        md += ["", "## Calls", ""]
        md += table(board["calls"], [("Decoder", "decoder"), ("Calls", "calls"),
                                     ("With talkgroup", "with_talkgroup"), ("With source", "with_source"),
                                     ("Encrypted", "encrypted"), ("Overlap a trunker call", "overlap_trunker_call"),
                                     ("Talkgroup agrees %", "talkgroup_agrees_pct"),
                                     ("Source known to both", "source_both_known"),
                                     ("Source agrees %", "source_agrees_pct")])
    if board["transmissions"]:
        t = board["transmissions"]
        md += ["", "## Transmissions", "",
               f"{t['transmissions']} transmissions: voice grants that at least one decoder followed to voice "
               f"({t['grants_on_busy_channel']} grants to a channel already carrying voice left out).", ""]
        md += table(t["decoders"], [("Decoder", "decoder"), ("Captured", "captured"), ("Captured %", "captured_pct"),
                                    ("Grant to first LDU, median s", "latency_median_s"),
                                    ("p90 s", "latency_p90_s"), ("First LDU late %", "first_ldu_late_pct"),
                                    ("First LDU impaired %", "first_ldu_impaired_pct"),
                                    ("First LDU lost %", "first_ldu_lost_pct")])
    return "\n".join(md) + "\n"


def summary(boards):
    md = ["# Benchmark summary", "",
          "Per recording; details in each recording's scoreboard and definitions in docs/BENCHMARK.md.", ""]
    rows = []
    for b in boards:
        by = lambda section, name: next((r for r in (section or []) if r["decoder"] == name), {})  # noqa: E731
        for name in b["decoders"]:
            c, cc = by(b["cost"], name), by(b["control"], name)
            q = by((b["voice"] or {}).get("quality"), name)
            t = by((b["transmissions"] or {}).get("decoders"), name)
            rows.append({"recording": b["recording"].upper(), "decoder": name, "tsbks": cc.get("tsbks"),
                         "only": cc.get("only_this_decoder"), "ldus": q.get("ldus"),
                         "clean_pct": q.get("clean_pct"), "impaired_pct": q.get("impaired_pct"),
                         "captured_pct": t.get("captured_pct"), "latency": t.get("latency_median_s"),
                         "lost": t.get("first_ldu_lost_pct"), "cpu_s": c.get("cpu_s"),
                         "rt": c.get("realtime_x_one_core")})
    md += table(rows, [("Recording", "recording"), ("Decoder", "decoder"), ("TSBKs", "tsbks"),
                       ("Only this decoder", "only"), ("LDUs", "ldus"), ("Clean %", "clean_pct"),
                       ("Impaired %", "impaired_pct"), ("Transmissions captured %", "captured_pct"),
                       ("Grant to voice, median s", "latency"), ("First LDU lost %", "lost"),
                       ("CPU s", "cpu_s"), ("x real time, one core", "rt")])
    return "\n".join(md) + "\n"


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--in-dir", required=True, help="directory of <decoder>_<recording>.jsonl")
    p.add_argument("--out-dir", required=True)
    p.add_argument("--seconds", action="append", default=[], metavar="REC=S",
                   help="recording length in seconds (repeatable); default: the last time seen")
    args = p.parse_args(argv)
    seconds = {k: float(v) for k, v in (s.split("=", 1) for s in args.seconds)}
    os.makedirs(args.out_dir, exist_ok=True)
    boards = []
    for recording, objects in sorted(load_dir(args.in_dir).items()):
        board = score(recording, objects, seconds.get(recording))
        boards.append(board)
        with open(os.path.join(args.out_dir, recording + ".json"), "w") as f:
            json.dump(board, f, indent=1, sort_keys=True)
            f.write("\n")
        with open(os.path.join(args.out_dir, recording + ".md"), "w") as f:
            f.write(markdown(board))
        print(os.path.join(args.out_dir, recording + ".md"))
    with open(os.path.join(args.out_dir, "summary.md"), "w") as f:
        f.write(summary(boards))


if __name__ == "__main__":
    main()
