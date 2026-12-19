# Voice Quality Metrics (`--quality`)

`p25 trunk --quality` reports how good each call sounded and why. `p25 cc
--quality` reports the control channel's signal figures. Without the flag,
the output does not change at all.

The figures fall in two groups:

- **What the listener hears.** Every IMBE frame is sorted by the vocoder's
  own repeat and mute rules (TIA-102.BABA, equations 96 to 98) as clean,
  corrected, repeated, muted or silence. Frames that never decoded are
  counted as lost.
- **Why.** The demodulator measures how far each symbol lands from its
  ideal point (EVM), the phase or deviation error, an SNR estimate, and the
  received power. It does this only while it is synced to a data unit.

## Where the figures appear

| Mode | Output |
|------|--------|
| `trunk --json-output --quality` | A `call_quality` line as each call ends. At the end of the run, one `channel_quality` line per channel, in ascending frequency order. |
| `trunk --quality` (stats mode) | Each stats line gets a `quality:` part, and a per-channel table is printed on stderr at the end. |
| `cc --quality` | One `channel_quality` line (`role: "control"`) at the end. |

The `quality:` part of a stats line covers the last 10 s:

```text
quality: vf=812 impaired=4.2% snr=13.8dB worst=852.7375/18.3%
```

| Part | Meaning |
|------|---------|
| `vf` | Voice frames decoded. |
| `impaired` | Share of the frames that were impaired (see below). |
| `snr` | SNR estimate. |
| `worst` | The channel with the highest impaired share, among channels expecting at least 100 frames. |

A dash means there was nothing to measure.

## `call_quality`

```jsonl
{"type":"call_quality","call_id":12,"frequency":851.625,"talkgroup":3277,"source":1001,"encrypted":false,"grant_options":{"service_options":4,"emergency":false,"encrypted":false,"duplex":false,"packet":false,"priority":4},"frames_expected":640,"clean":300,"corrected":250,"repeated":40,"muted":0,"silence":2,"lost":48,"clean_pct":46.88,"corrected_pct":39.06,"repeated_pct":6.25,"muted_pct":0.0,"lost_pct":7.5,"impaired_pct":13.75,"corrected_bits_mean":1.66,"fec_ber_pct":1.21,"symbols":1000,"evm_pct":23.56,"evm_db":-12.6,"phase_error_rms_deg":13.5,"deviation_error_rms_hz":null,"snr_est_db":14.1,"power_dbfs":-40.0,"sync_losses":4,"ldus_missed":5}
```

| Field | Unit | Meaning |
|-------|------|---------|
| `call_id` | | The call's identifier, as in its call events (`--serve`). |
| `frequency` | MHz | Voice channel receive frequency. |
| `talkgroup` | | Talkgroup of the call. |
| `patched_talkgroups` | | Only when `talkgroup` is the supergroup of a patch active as the call ended: the patched talkgroups, ascending (see the README). Absent otherwise. |
| `source` | | Radio ID of the talker, or null if it was never known. |
| `encrypted` | | True if most frames came from encrypted transmissions. The vote uses the header's ALGID, the LDU2 ALGID and the link control's encryption bit. Encrypted frames are never classed as repeated or silence by their content. On late entry (no header), the frames of the first LDU are classified before any vote arrives and count as clear, so an encrypted call joined late shows some repeated or silence frames from its ciphertext. |
| `grant_options` | | The service options of the call's latest grant (TIA-102.AABC-E §2.3.24): the raw `service_options` octet and its `emergency`, `encrypted` (protected), `duplex`, `packet` and `priority` fields. Null when the call was set up only by grant updates, which carry no service options. `encrypted` here is what the grant announced; the top-level `encrypted` is what the frames showed. |
| `frames_expected` | frames | Decoded plus lost. One frame is 20 ms of audio. |
| `clean` | frames | Decoded with no bit errors corrected. |
| `corrected` | frames | FEC corrected some bit errors, and the vocoder played the frame. |
| `repeated` | frames | The vocoder repeats the previous frame instead. This happens when the frame is invalid (b0 is not 0 to 207, or 216 to 219), or when it has too many errors (e0 ≥ 2 and eT ≥ 10 + 40·εR). The listener hears a stutter. |
| `muted` | frames | Muted, because the error rate εR is above 0.0875. |
| `silence` | frames | Silence frames (b0 is 216 to 219). Not damage. |
| `lost` | frames | Never decoded. A frame is lost when its whole LDU was missed between two LDUs of one transmission. It is also lost when its LDU ended before all 9 frames decoded, through a Golay failure or lost sync. LDUs missed before a transmission's first decoded LDU or after its last one are not counted, nor is a final partial LDU when the call ends by timeout with no terminator or next NID. So `lost` is a lower bound, most of all on weak channels. |
| `*_pct` | % | Each count above as a share of `frames_expected` (2 decimals). |
| `impaired_pct` | % | (repeated + muted + lost) / frames_expected. This is the headline figure. |
| `corrected_bits_mean` | bits | Bit errors corrected per decoded frame. |
| `fec_ber_pct` | % | Corrected bits over the protected bits of the decoded frames (137 per frame). |
| `symbols` | symbols | Symbols measured: those inside data units. |
| `evm_pct`, `evm_db` | %, dB | RMS error vector magnitude relative to the RMS ideal symbol. For CQPSK that is the unit circle (phase EVM). For C4FM it is the RMS of the ideal levels ±1 and ±3, √5 levels. |
| `phase_error_rms_deg` | degrees | CQPSK: RMS phase error of the differential symbols. Null for C4FM. |
| `deviation_error_rms_hz` | Hz | C4FM: RMS deviation error (one level is 600 Hz). Null for CQPSK. |
| `snr_est_db` | dB | CQPSK: Es/N0 estimated from the phase error. The demodulator's own 1.1° error floor is removed first, and the receive filter's effective noise bandwidth on the on-air pulse (0.73 dB wider than the symbol rate) is added back. Within 0.25 dB of the true Es/N0 from 10 to 30 dB on a synthetic signal with the measured SRRCS pulse. At 8 dB it reads about 1 dB high, and below that it saturates near 8 dB. Above about 30 dB the floor dominates, so a high figure means only "very clean". 40 dB is the maximum. In a wideband decode the decimator narrows the noise bandwidth a little, so the figure reads 0.3 to 0.5 dB high. Null for C4FM. |
| `power_dbfs` | dBFS | Mean received power while synced: the IF power (channel filtered, before any AGC) averaged over each measured symbol's period. 0 dBFS is \|x\|² = 1. |
| `sync_losses` | | Transmissions that missed at least one whole LDU. |
| `ldus_missed` | LDUs | Whole LDUs missed (each is 9 frames, 180 ms). |

Figures are null when there is nothing to measure. For example, the
percentages are null with no frames expected, and the symbol figures are
null with no symbols. Decibels, degrees and hertz are rounded to 1 decimal;
percentages and means to 2.

## `channel_quality`

```jsonl
{"type":"channel_quality","frequency":851.625,"role":"voice","calls":7,"frames_expected":640,...,"ldus_missed":5,"idle_power_dbfs":-70.0}
```

| Field | Unit | Meaning |
|-------|------|---------|
| `role` | | `voice` or `control`. |
| `calls` | | Calls that ended on the channel. |
| `idle_power_dbfs` | dBFS | Mean IF power while the channel was idle and unsynced. Measurement runs from 100 ms after a voice terminator until the next transmission. Null on control channels and on channels never idle after a terminator. |
| `carrier_offset_hz` | Hz | Control channels (CQPSK) only: the carrier's offset from the tuned frequency at the end of the run, as the AFC settled on it (#162). Absent while unknown. |
| `lo_ppm` | ppm | With `carrier_offset_hz`, when the channel's frequency is known: the receiver's LO error it implies. |

The other fields have the same meaning as in `call_quality`, summed over
the whole run. A control channel has symbol figures only.

The idle power is the floor the channel's calls have to beat. If it is high
(compared with other channels, or with `power_dbfs` during calls), something
else is on the frequency, such as another site's co-channel transmitter or
local interference. A weak signal shows as low `power_dbfs` with a normal
idle power.

## Reading the figures

On the SRRCS rush-hour capture the two groups separate cleanly:

| Group | Phase error | SNR | Impaired |
|-------|-------------|-----|----------|
| Channels that sound clean | 1.8 to 4° | 24 to 33 dB | under 1.2% |
| Channels that sound bad | 8 to 11.5° | 15 to 18 dB | 2.4 to 5% |

As a rough guide for CQPSK: below 7° (SNR above 19 dB) sounds clean.
Around 9° (17 dB) the listener hears the odd repeat. From 11° (15 dB)
repeats are frequent, and above about 15° (12 dB) the audio breaks up.
Clean channels read about 2 to 3°, near the demodulator's own floor. The
control channels measure 2.9° (RUSH1M) and 3.3° (rush hour) to 5.2° (the
CC sample).

These figures are for the receive filter flat over the pulse the SRRCS
transmitters actually send (#165: a Gaussian measured on the air, much
wider than the TIA-102.BAAA-B raised cosine). With the earlier filter,
flat only over the BAAA-B band (#155), the filter itself cut the pulse:
clean channels read 4 to 6.5° and the bad ones 11 to 13.5° with 5 to 9%
impaired. Before #155, with an RRC receive filter, even clean channels
read 10 to 12° and the bad ones 17 to 18° with 21 to 33% impaired.

To compare these figures between two decodes, per channel and per class,
see [TUNING.md](TUNING.md).
