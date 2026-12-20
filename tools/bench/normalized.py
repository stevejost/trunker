"""The benchmark's normalised decoder output (#160), and what every tool
derives from it the same way.

One JSONL file per (decoder, recording), one object per line:

  {"kind": "run", "decoder", "version", "config", "cpu_user_s", "cpu_sys_s",
   "wall_s", "max_rss_kb", "clock", ...}                      first line
  {"kind": "tsbk", "t", "octets": "<hex of octets 0-9>"}      CRC-valid TSBK
  {"kind": "tsbk", "t", "mfid", "opcode", "last_block", "fields": {...}}
                                     the same, from a decoder without octets
  {"kind": "voice", "t", "freq_hz", "frame": "LDU1"|"LDU2"|null,
   "imbe_errors": [9 ints] or null}                           one voice LDU
  {"kind": "call", "start", "end", "freq_hz", "talkgroup", "source",
   "encrypted"}

`t` is seconds from the start of the recording, stamped when the message
was complete (a voice LDU at its end). The run line's `clock` says where
the times come from: "sample" (sample position), "wall" (wall clock of a
real-time replay, mapped to the recording) or "broadcast" (the system's
SYNC_BCST time; see trunker_normalize.py). An optional `time_resolution_s`
says how coarse the times are; the scorer gives no timing figures for a
decoder whose times are coarser than its jitter allowance. The records need
not be in time order; TSBKs are kept in the order the decoder emitted them.

TSBK identity. trunker prints decoded fields, the others raw octets, so
TSBKs are compared by a key built from decoded fields: `tsbk_key` turns
either form into (MFID, opcode, last block, the message's own fields). For
octets the fields are parsed here as trunker parses them (TIA-102.AABC-E,
the layouts in crates/trunker/src/p25/tsbk.rs), leaving out fields trunker
derives (frequencies, which need the band plan, and flags it splits out of
a raw octet that is already in the key). A message trunker parses but this
module does not (TIME_DATE_ANN) is keyed by name only.

Python 3 standard library only.
"""

import datetime
import json
import os
import struct

# TSBK octet 0 (TIA-102.AABB-B §2.1): last block, protected, 6-bit opcode.
LAST_BLOCK_FLAG = 0x80
PROTECTED_FLAG = 0x40
OPCODE_MASK = 0x3F
# Manufacturer IDs: standard (0x00, and 0x01 for the same messages) and Motorola.
MFID_STANDARD = (0x00, 0x01)
MFID_MOTOROLA = 0x90

# Opcodes this module keys by their fields.
GRP_V_CH_GRANT = 0x00
MOT_GRG_CN_GRANT = 0x02
SYNC_BCST = 0x30
IDEN_UP_TDMA = 0x33
IDEN_UP_VU = 0x34
TIME_DATE_ANN = 0x35
IDEN_UP = 0x3D

# SYNC_BCST time: years from 2000, microslots of 7.5 ms (AABC-E §6.2.33).
SYNC_YEAR_BASE = 2000
MICROSLOT_S = 0.0075
MICROSLOTS_PER_MINUTE = 8000

# Slots per carrier by IDEN_UP_TDMA Channel Type (AABC-E Table 2.3.40-1).
SLOTS_PER_CARRIER = {0: 1, 1: 1, 2: 1, 3: 2, 4: 4, 5: 2}

# One LDU: nine 20 ms IMBE frames (TIA-102.BAAA-B).
LDU_S = 0.18

# Impaired codeword, the same for every decoder. Each decoder reports the
# FEC bit errors it corrected per IMBE codeword (total over u0..u6), and only
# that total is common to all of them, so this applies the parts of the
# TIA-102.BABA-A rules that need only the total: the error rate eR of Eq 96,
# the repeat threshold eT >= 10 + 40 eR of Eq 98 (without Eq 97's e0 >= 2,
# which needs the u0 errors alone), and the mute rule eR > 0.0875 (§7.8).
# Without Eq 97 it marks at least as many frames as BABA does.
ERROR_RATE_DECAY = 0.95
ERROR_RATE_GAIN = 0.000365
REPEAT_BASE = 10.0
REPEAT_SLOPE = 40.0
MUTE_RATE = 0.0875


def read_jsonl(path, numbered=False):
    """The objects of a JSONL file; a line cut short at the end is skipped.
    With `numbered`, (line number, object) pairs."""
    out = []
    with open(path) as f:
        for number, line in enumerate(f, start=1):
            line = line.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                continue
            out.append((number, obj) if numbered else obj)
    return out


def write_jsonl(path, objects):
    with open(path, "w") as f:
        for obj in objects:
            f.write(json.dumps(obj, separators=(",", ":"), sort_keys=True) + "\n")


# ------------------------------------------------------------- recordings, processes

WAV_MAGIC = (b"RIFF", b"RF64")
# The chunks before an SDRconnect WAV's data fit well inside this.
WAV_HEADER_READ = 65536
RF64_SIZE_IN_DS64 = 0xFFFFFFFF


def wav_layout(path):
    """(data offset, data bytes, sample rate, channels, bits per sample) of a
    RIFF or RF64 WAV, or None if `path` is not a WAV. An RF64 file's data
    size comes from its ds64 chunk; a size past the end of the file is cut
    to the file."""
    with open(path, "rb") as f:
        head = f.read(WAV_HEADER_READ)
    if head[:4] not in WAV_MAGIC or head[8:12] != b"WAVE":
        return None
    pos, rate, channels, bits, ds64_data = 12, None, None, None, None
    while pos + 8 <= len(head):
        chunk, size = head[pos:pos + 4], struct.unpack("<I", head[pos + 4:pos + 8])[0]
        body = pos + 8
        if chunk == b"ds64":
            ds64_data = struct.unpack("<Q", head[body + 8:body + 16])[0]
        elif chunk == b"fmt ":
            _, channels, rate, _, _, bits = struct.unpack("<HHIIHH", head[body:body + 16])
        elif chunk == b"data":
            if size == RF64_SIZE_IN_DS64 and ds64_data is not None:
                size = ds64_data
            return body, min(size, os.path.getsize(path) - body), rate, channels, bits
        pos = body + size + (size & 1)
    raise ValueError(f"{path}: no data chunk in the WAV header")


def child_pids(pid):
    """The PIDs of `pid`'s child processes (empty if it has gone)."""
    try:
        with open(f"/proc/{pid}/task/{pid}/children") as f:
            return [int(x) for x in f.read().split()]
    except OSError:
        return []


def parse_time_v(path):
    """cpu_user_s, cpu_sys_s, wall_s and max_rss_kb from `/usr/bin/time -v`."""
    names = {"User time (seconds)": "cpu_user_s", "System time (seconds)": "cpu_sys_s",
             "Maximum resident set size (kbytes)": "max_rss_kb",
             "Elapsed (wall clock) time (h:mm:ss or m:ss)": "wall_s"}
    out = {}
    try:
        with open(path) as f:
            lines = f.readlines()
    except OSError:
        return out
    for line in lines:
        label, _, value = line.strip().rpartition(": ")
        name = names.get(label)
        if name == "wall_s":
            seconds = 0.0
            for part in value.split(":"):
                seconds = seconds * 60 + float(part)
            out[name] = round(seconds, 2)
        elif name == "max_rss_kb":
            out[name] = int(value)
        elif name:
            out[name] = float(value)
    return out


# ---------------------------------------------------------------- TSBK fields

def _u16(b, i):
    return (b[i] << 8) | b[i + 1]


def _u24(b, i):
    return (b[i] << 16) | (b[i + 1] << 8) | b[i + 2]


def _wacn_system(b):
    """WACN (20 bits) and system ID (12 bits) in octets 3-6."""
    wacn = (b[3] << 12) | (b[4] << 4) | (b[5] >> 4)
    return "0x%05X" % wacn, "0x%03X" % (((b[5] & 0x0F) << 8) | b[6])


def _system_id(b):
    return "0x%03X" % (((b[3] & 0x0F) << 8) | b[4])


def _signed_offset(uplink_above, magnitude):
    if uplink_above:
        return magnitude or None
    return -magnitude


def _iden_up(b):
    word = int.from_bytes(b[2:10], "big")
    raw = (word >> 42) & 0x1FF
    return {"identifier": word >> 60, "transmit_offset": _signed_offset(raw >> 8, (raw & 0xFF) * 250_000),
            "channel_spacing": ((word >> 32) & 0x3FF) * 125, "base_frequency": (word & 0xFFFFFFFF) * 5}


def _iden_up_vu_tdma(b, tdma):
    word = int.from_bytes(b[2:10], "big")
    raw = (word >> 42) & 0x3FFF
    spacing = ((word >> 32) & 0x3FF) * 125
    fields = {"identifier": word >> 60, "transmit_offset": _signed_offset(raw >> 13, (raw & 0x1FFF) * spacing),
              "channel_spacing": spacing, "base_frequency": (word & 0xFFFFFFFF) * 5}
    if tdma:
        fields["channel_type"] = (word >> 56) & 0x0F
    return fields


def _ack_rsp_fne(b):
    valid, extended = bool(b[2] & 0x80), b[2] & 0x40
    wacn, system = _wacn_system(b) if valid and extended else (None, None)
    return {"additional_info_valid": valid, "service_type": b[2] & 0x3F,
            "source": _u24(b, 4) if valid and not extended else None, "wacn": wacn,
            "system_id": system, "target": _u24(b, 7)}


# DENY_RSP and QUE_RSP Additional Information by service type (AABC-E
# §6.2.5, §6.2.14): group services, unit-to-unit services, telephone.
GROUP_AUDIENCE_SERVICES = (0x00, 0x11)
UNIT_AUDIENCE_SERVICES = (0x04, 0x05, 0x10)
TELEPHONE_SERVICES = (0x08, 0x09, 0x0A)


def _service_response(b, queued=False):
    valid, service = bool(b[2] & 0x80), b[2] & 0x3F
    fields = {"additional_info_valid": valid, "service_type": service, "reason": b[3],
              "call_options": None, "talkgroup": None, "call_target": None, "additional": None,
              "target": _u24(b, 7)}
    if queued:
        fields["queue_time_s"] = None
    if not valid:
        return fields
    if service in GROUP_AUDIENCE_SERVICES:
        fields.update(call_options=b[4], talkgroup=_u16(b, 5))
    elif service in UNIT_AUDIENCE_SERVICES:
        fields["call_target"] = _u24(b, 4)
    elif queued and service in TELEPHONE_SERVICES:
        fields["queue_time_s"] = _u24(b, 4) * 5
    else:
        fields["additional"] = b[4:7].hex().upper()
    return fields


def _unit_to_unit_grant(b):
    return {"channel": _u16(b, 2), "target": _u24(b, 4), "source": _u24(b, 7)}


def _target_and_source(b):
    return {"target": _u24(b, 4), "source": _u24(b, 7)}


def _telephone_grant(b):
    timer = _u16(b, 5)
    return {"service_options": b[2], "channel": _u16(b, 3),
            "call_timer_ms": timer * 100 if timer else None, "unit": _u24(b, 7)}


def _sync_bcst(b):
    return {"flags": "0x%02X%02X%02X" % (b[2], b[3], b[4]), "microslot": _u16(b, 8) & 0x1FFF,
            "system_minute": _sync_minute(b)}


def _sync_minute(b):
    """'YYYY-MM-DDTHH:MM' of a SYNC_BCST, or None for an invalid time."""
    word = int.from_bytes(b[5:10], "big")
    try:
        minute = datetime.datetime(SYNC_YEAR_BASE + ((word >> 33) & 0x7F), (word >> 29) & 0x0F,
                                   (word >> 24) & 0x1F, (word >> 19) & 0x1F, (word >> 13) & 0x3F)
    except ValueError:
        return None
    if word & 0x1FFF >= MICROSLOTS_PER_MINUTE:
        return None
    return minute.strftime("%Y-%m-%dT%H:%M")


# (MFID class, opcode) -> octets 0-9 to the fields trunker reports raw.
STANDARD_FIELDS = {
    0x00: lambda b: {"service_options": b[2], "channel": _u16(b, 3), "talkgroup": _u16(b, 5),
                     "source": _u24(b, 7)},
    0x02: lambda b: {"channel_a": _u16(b, 2), "talkgroup_a": _u16(b, 4), "channel_b": _u16(b, 6),
                     "talkgroup_b": _u16(b, 8)},
    0x03: lambda b: {"service_options": b[2], "transmit_channel": _u16(b, 4),
                     "receive_channel": _u16(b, 6), "talkgroup": _u16(b, 8)},
    0x04: _unit_to_unit_grant,
    0x05: lambda b: {"service_options": b[2], "target": _u24(b, 4), "source": _u24(b, 7)},
    0x06: _unit_to_unit_grant,
    0x08: _telephone_grant,
    0x09: _telephone_grant,
    0x14: lambda b: {"service_options": b[2], "transmit_channel": _u16(b, 3),
                     "receive_channel": _u16(b, 5), "target": _u24(b, 7)},
    0x15: lambda b: {"service_options": b[2], "data_access_control": _u16(b, 5), "target": _u24(b, 7)},
    0x16: lambda b: {"service_options": b[2], "autonomous_access": bool(b[3] & 0x80),
                     "requested_access": bool(b[3] & 0x40), "transmit_channel": _u16(b, 4),
                     "receive_channel": _u16(b, 6), "data_access_control": _u16(b, 8)},
    0x1D: lambda b: {"transmit_time_s": b[2], "silent": bool(b[3] & 0x80), "transmit_multiplier": b[3] & 0x03,
                     "source": _u24(b, 4), "target": _u24(b, 7)},
    0x1F: _target_and_source,
    0x20: _ack_rsp_fne,
    0x21: lambda b: _service_response(b, queued=True),
    0x24: lambda b: {"class": b[2], "operand": b[3], "arguments": _u24(b, 4), "target": _u24(b, 7)},
    0x27: _service_response,
    0x28: lambda b: {"local_global": b[2] >> 7, "group_affiliation_value": b[2] & 0x03,
                     "announcement_group": _u16(b, 3), "group": _u16(b, 5), "target": _u24(b, 7)},
    0x29: lambda b: {"rfss_id": b[2], "site_id": b[3], "transmit_channel": _u16(b, 4),
                     "receive_channel": _u16(b, 7), "service_class": "0x%02X" % b[9]},
    0x2A: _target_and_source,
    0x2C: lambda b: {"response": (b[2] >> 4) & 0x03, "system_id": "0x%03X" % (((b[2] & 0x0F) << 8) | b[3]),
                     "source_id": _u24(b, 4), "source_address": _u24(b, 7)},
    0x2F: lambda b: dict(zip(("wacn", "system_id"), _wacn_system(b)), source=_u24(b, 7)),
    SYNC_BCST: _sync_bcst,
    IDEN_UP_TDMA: lambda b: _iden_up_vu_tdma(b, True),
    IDEN_UP_VU: lambda b: _iden_up_vu_tdma(b, False),
    0x38: lambda b: {"wuid_validity": b[2], "services_available": "0x%06X" % _u24(b, 3),
                     "services_supported": "0x%06X" % _u24(b, 6), "request_priority_level": b[9] & 0x07},
    0x39: lambda b: {"rfss_id": b[2], "site_id": b[3], "channel_1": _u16(b, 4),
                     "service_class_1": "0x%02X" % b[6], "channel_2": _u16(b, 7),
                     "service_class_2": "0x%02X" % b[9]},
    0x3A: lambda b: {"lra": b[2], "roamer_reaccess_control": bool(b[3] & 0x20),
                     "network_active": bool(b[3] & 0x10), "system_id": _system_id(b), "rfss_id": b[5],
                     "site_id": b[6], "channel": _u16(b, 7), "service_class": "0x%02X" % b[9]},
    0x3B: lambda b: dict(zip(("wacn", "system_id"), _wacn_system(b)), lra=b[2], channel=_u16(b, 7),
                         service_class="0x%02X" % b[9]),
    0x3C: lambda b: {"lra": b[2], "conventional": bool(b[3] & 0x80), "failure": bool(b[3] & 0x40),
                     "valid": bool(b[3] & 0x20), "network_active": bool(b[3] & 0x10),
                     "system_id": _system_id(b), "rfss_id": b[5], "site_id": b[6], "channel": _u16(b, 7),
                     "service_class": "0x%02X" % b[9]},
    IDEN_UP: _iden_up,
}
def _motorola_group_regroup(b):
    """MOT_GRG_ADD_CMD and MOT_GRG_DEL_CMD: a supergroup and three talkgroups."""
    return {"supergroup": _u16(b, 2), "talkgroups": [_u16(b, 4), _u16(b, 6), _u16(b, 8)]}


MOTOROLA_FIELDS = {
    0x00: _motorola_group_regroup,
    0x01: _motorola_group_regroup,
    MOT_GRG_CN_GRANT: lambda b: {"service_options": b[2], "channel": _u16(b, 3), "supergroup": _u16(b, 5),
                                 "source": _u24(b, 7)},
    0x03: lambda b: {"channel_a": _u16(b, 2), "supergroup_a": _u16(b, 4), "channel_b": _u16(b, 6),
                     "supergroup_b": _u16(b, 8)},
}
# Standard messages whose arguments trunker withholds (STS_UPDT, MSG_UPDT,
# LOC_REG_RSP: WITHHELD_STANDARD_OPCODES in p25/tsbk.rs), so no decoder's
# argument octets are kept for them.
WITHHELD = {0x18, 0x1C, 0x2B}
# Messages trunker parses but this module keys by name only, and the
# withheld ones.
NAME_ONLY = {TIME_DATE_ANN} | WITHHELD
# trunker's message names (AABC-E), for showing octet-only decoders' TSBKs.
STANDARD_NAMES = {
    0x00: "GRP_V_CH_GRANT", 0x02: "GRP_V_CH_GRANT_UPDT", 0x03: "GRP_V_CH_GRANT_UPDT_EXP",
    0x04: "UU_V_CH_GRANT", 0x05: "UU_ANS_REQ", 0x06: "UU_V_CH_GRANT_UPDT", 0x08: "TELE_INT_CH_GRANT",
    0x09: "TELE_INT_CH_GRANT_UPDT", 0x14: "SN-DATA_CHN_GNT", 0x15: "SN-DATA_PAGE_REQ",
    0x16: "SN-DATA_CHN_ANN_EXP", 0x1D: "RAD_MON_CMD", 0x1F: "CALL_ALRT", 0x20: "ACK_RSP_FNE",
    0x21: "QUE_RSP", 0x24: "EXT_FNCT_CMD", 0x27: "DENY_RSP", 0x28: "GRP_AFF_RSP", 0x29: "SCCB_EXP",
    0x2A: "GRP_AFF_Q", 0x2C: "U_REG_RSP", 0x2F: "U_DE_REG_ACK", 0x30: "SYNC_BCST", 0x33: "IDEN_UP_TDMA",
    0x34: "IDEN_UP_VU", 0x35: "TIME_DATE_ANN", 0x38: "SYS_SRV_BCST", 0x39: "SCCB", 0x3A: "RFSS_STS_BCST",
    0x3B: "NET_STS_BCST", 0x3C: "ADJ_STS_BCST", 0x3D: "IDEN_UP",
}
MOTOROLA_NAMES = {0x00: "MOT_GRG_ADD_CMD", 0x01: "MOT_GRG_DEL_CMD", 0x02: "MOT_GRG_CN_GRANT", 0x03: "MOT_GRG_CN_GRANT_UPDT"}


def message_name(mfid, opcode):
    """trunker's name for a TSBK, or 'MFID 0xMM opcode 0xOO'."""
    names = STANDARD_NAMES if mfid in MFID_STANDARD else MOTOROLA_NAMES if mfid == MFID_MOTOROLA else {}
    return names.get(opcode) or "MFID 0x%02X opcode 0x%02X" % (mfid, opcode)


def field_parser(mfid, opcode):
    if mfid in MFID_STANDARD:
        return STANDARD_FIELDS.get(opcode)
    if mfid == MFID_MOTOROLA:
        return MOTOROLA_FIELDS.get(opcode)
    return None


def tsbk_from_octets(octets_hex):
    """(mfid, opcode, last_block, fields) of a TSBK from octets 0-9.

    fields is {"data": <octets 2-9>} for a protected TSBK and for a message
    trunker does not parse, as trunker reports those."""
    b = bytes.fromhex(octets_hex)
    mfid, opcode, last = b[1], b[0] & OPCODE_MASK, bool(b[0] & LAST_BLOCK_FLAG)
    if b[0] & PROTECTED_FLAG:
        return mfid, opcode, last, {"data": b[2:10].hex().upper()}
    if mfid in MFID_STANDARD and opcode in NAME_ONLY:
        return mfid, opcode, last, {}
    parser = field_parser(mfid, opcode)
    if parser is None:
        return mfid, opcode, last, {"data": b[2:10].hex().upper()}
    return mfid, opcode, last, parser(b)


def tsbk_from_trunker(line):
    """(mfid, opcode, last_block, fields) of one of trunker's TSBK lines."""
    mfid, opcode = line["manufacturer_id"], int(line["opcode"], 16)
    last = line["last_block"]
    if "data" in line:
        return mfid, opcode, last, {"data": line["data"].upper()}
    if mfid in MFID_STANDARD and opcode in NAME_ONLY:
        return mfid, opcode, last, {}
    parser = field_parser(mfid, opcode)
    if parser is None:
        # trunker parsed this message but this module cannot key it, so it
        # would never match another decoder's octets: fail, don't miscount.
        raise ValueError("no field parser for %s (MFID 0x%02X opcode 0x%02X): add one to normalized.py"
                         % (line.get("name"), mfid, opcode))
    names = parser(bytes(10)).keys()
    fields = {name: line.get(name) for name in names if name != "system_minute"}
    if mfid in MFID_STANDARD and opcode == SYNC_BCST:
        time = line.get("system_time")
        fields["system_minute"] = time[:16] if time else None
    return mfid, opcode, last, fields


def tsbk_parts(record):
    """(mfid, opcode, last_block, fields) of a normalised tsbk record."""
    if "octets" in record:
        return tsbk_from_octets(record["octets"])
    return record["mfid"], record["opcode"], record["last_block"], record["fields"]


def tsbk_key(record):
    """A TSBK's identity, as text: equal for the same message from any decoder."""
    return json.dumps(tsbk_parts(record), sort_keys=True, separators=(",", ":"))


def sync_seconds(parts):
    """System time of a SYNC_BCST in seconds since 2000-01-01, or None."""
    mfid, opcode, _, fields = parts
    if mfid not in MFID_STANDARD or opcode != SYNC_BCST or not fields.get("system_minute"):
        return None
    minute = datetime.datetime.strptime(fields["system_minute"], "%Y-%m-%dT%H:%M")
    since = minute - datetime.datetime(SYNC_YEAR_BASE, 1, 1)
    return since.total_seconds() + fields["microslot"] * MICROSLOT_S


# ------------------------------------------------------------- band plan, voice

def channel_plan(tsbk_records):
    """identifier -> (base Hz, spacing Hz, slots per carrier), from the
    IDEN_UP family among the records (the last one of each identifier)."""
    plan = {}
    for record in tsbk_records:
        mfid, opcode, _, fields = tsbk_parts(record)
        if mfid not in MFID_STANDARD or opcode not in (IDEN_UP, IDEN_UP_VU, IDEN_UP_TDMA):
            continue
        slots = SLOTS_PER_CARRIER.get(fields.get("channel_type"), 1) if opcode == IDEN_UP_TDMA else 1
        plan[fields["identifier"]] = (fields["base_frequency"], fields["channel_spacing"], slots)
    return plan


def channel_hz(plan, channel):
    """Downlink frequency of a 16-bit channel (4-bit identifier, 12-bit
    number; AABC-E §2.3.9), or None if the identifier is unknown."""
    entry = plan.get(channel >> 12)
    if entry is None:
        return None
    base, spacing, slots = entry
    return base + spacing * ((channel & 0x0FFF) // slots)


def voice_grant(parts):
    """(channel, talkgroup, source) of a group voice grant, or None.

    GRP_V_CH_GRANT starts a transmission; so does the Motorola patch-group
    grant, whose talkgroup is the supergroup."""
    mfid, opcode, _, fields = parts
    if mfid in MFID_STANDARD and opcode == GRP_V_CH_GRANT and "talkgroup" in fields:
        return fields["channel"], fields["talkgroup"], fields["source"]
    if mfid == MFID_MOTOROLA and opcode == MOT_GRG_CN_GRANT and "supergroup" in fields:
        return fields["channel"], fields["supergroup"], fields["source"]
    return None


def impaired_flags(errors, rate=0.0):
    """Whether each codeword of one channel's stream is impaired (see
    ERROR_RATE_DECAY), and the error rate after them. `errors` are the
    corrected-bit totals in the order the channel carried them."""
    flags = []
    for total in errors:
        rate = ERROR_RATE_DECAY * rate + ERROR_RATE_GAIN * total
        flags.append(total >= REPEAT_BASE + REPEAT_SLOPE * rate or rate > MUTE_RATE)
    return flags, rate
