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
{"type":"call_quality","call_id":12,"frequency":851.625,"talkgroup":3277,"source":1001,"encrypted":false,"grant_options":{"service_options":4,"emergency":false,"encrypted":false,"duplex":false,"packet":false,"priority":4},"frames_expected":640,"clean":300,"corrected":250,"repeated":40,"muted":0,"silence":2,"lost":48,"clean_pct":46.88,"corrected_pct":39.06,"repeated_pct":6.25,"muted_pct":0.0,"lost_pct":7.5,"impaired_pct":13.75,"corrected_bits_mean":1.66,"fec_ber_pct":1.21,"symbols":1000,"evm_pct":23.56,"evm_db":-12.6,"phase_error_rms_deg":13.5,"deviation_error_rms_hz":null,"snr_est_db":14.1,"power_dbfs":-40.0,"sync_losses":4,"ldus_missed":5,"mos_estimate":1.5}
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
| `mos_estimate` | MOS | Estimated mean opinion score from the ITU-T G.107 E-model, 1.0 to 4.5 (IMBE tops out at 3.6), 1 decimal. An estimate from the frame counts, not a listener score: see [Estimated MOS](#estimated-mos-mos_estimate). Null with no frames expected, and for an encrypted call. |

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

## Estimated MOS (`mos_estimate`)

`mos_estimate` puts the frame counts on the familiar 1 to 5 opinion
scale with the E-model of ITU-T G.107 (06/2015). **It is an estimate,
not a listener MOS.** Nobody rated these calls: the figure is what the
E-model predicts for an IMBE call that lost the share of frames this one
did, and the two IMBE constants below are engineering estimates, not
published values. It is meant to be calibrated against listeners'
ratings of real calls. G.107's own MOS is a *conversational* estimate
(MOS<sub>CQE</sub>); a scanner listener only listens.

The calculation (`crates/trunker/src/decode/mos.rs`):

1. **Loss** Ppl, in percent, is `impaired_pct`: repeated, muted and lost
   frames over the frames expected.
2. **Effective equipment impairment** (G.107 Eq 7-29):
   Ie-eff = Ie + (95 − Ie) · Ppl / (Ppl / BurstR + Bpl).
3. **Rating factor**: R = 93.2 − Ie-eff. 93.2 is R with every G.107
   parameter at its default (G.107 §7.7, Table 3), so loudness, noise,
   echo and delay are taken as a default handset: trunker cannot know
   the listener's playback path. Delay matters only in a conversation,
   and the advantage factor A is 0 (G.107 Table 2 allows up to 10 for
   mobile users; that is the planner's choice, and 0 does not inflate
   the figure).
4. **MOS** (G.107 Eq B-4): 1 + 0.035 R + R (R − 60)(100 − R) · 7·10⁻⁶,
   held to 1.0 to 4.5. The equation dips just below 1 for R under 6.5,
   where it also falls as R rises; holding it at 1 keeps the MOS on its
   scale and never rising with more loss.

| Constant | Value | Source |
|----------|-------|--------|
| R with all defaults | 93.2 | G.107 (06/2015) §7.7 and Table 3. |
| Ie of IMBE (4.4 kbit/s voice, 7.2 kbit/s with FEC) | 23 | **Engineering estimate.** G.113 (09/2024) Appendix I lists no IMBE value. Its Table I.1 codecs nearest in bit rate span 19 to 24: G.723.1 ACELP 5.3 kbit/s 19, GSM half-rate VSELP 5.6 kbit/s 23, Japanese PDC VSELP 6.7 kbit/s 24. IMBE is below all three in rate, so it is unlikely to beat the best of them; this takes GSM half-rate's 23, toward the conservative end of the span, until calibration. |
| Bpl of IMBE's repeat and mute rules | 10.0 | **Engineering estimate.** G.113 Table I.4 lists no IMBE value. Its codec with the closest concealment is GSM-EFR, 10.0: 20 ms frames like IMBE, and concealment per GSM 06.61 that substitutes the last good frame's parameters. The schemes differ: GSM 06.61 attenuates step by step and mutes after consecutive bad frames, while full-rate IMBE (TIA-102.BABA-A §7.7 and §7.8) repeats without attenuation and mutes only when its error rate average exceeds 0.0875. IMBE hides long bursts worse, so this estimate probably errs high for burst loss. (G.113 Table I.4 derived 10.0 with EFR's Ie of 5, not 23.) G.711 without concealment is 4.3, and with G.711 Appendix I concealment 25.1. |
| BurstR | 1 (random loss) | G.113 Appendix I recommends the BurstR term only for codecs with an efficient codec-state concealment, Bpl ≥ 16, which IMBE's estimate is not. P25 loss is in fact bursty (a missed LDU loses 9 frames at once); the E-model offers no validated way to rate that for this kind of codec. |
| 95 | | The ceiling of Ie-eff, G.107 Eq 7-29. |
| 0, 100, 60, 0.035, 7·10⁻⁶, 1.0, 4.5 | | G.107 Eq B-4: the R scale, the cubic term's inflection, its coefficients and the MOS scale. |

With these constants a call with no loss scores 3.6 (R = 70.2), the
lower edge of the "some users dissatisfied" band of G.107 Table B.1. 1%
loss gives 3.3, 2.5% 2.9, 5% 2.4, 10% 1.8, and 20% 1.3. Beyond 20% the
E-model is extrapolated (G.107 Table 3 allows Ppl up to 20%), and the
estimate rounds to 1.0 from about 46%.

**Which frames count as lost.** The E-model counts packets the decoder
did not get, with Bpl rating how well the codec hides them. In IMBE
terms:

- *Repeated* frames are lost: the decoder discarded the frame and
  concealed it by repeating the previous one. That concealment is what
  Bpl rates.
- *Muted* frames are lost: the decoder replaced them with comfort noise.
- *Lost* frames are lost: they never arrived.
- *Clean*, *corrected* and *silence* frames are received. A corrected
  frame decodes as sent, except for errors in the 7 unprotected bits and
  beyond what the codes correct; the vocoder's own repeat rule catches
  frames with many errors. The residual errors of the frames it plays
  are not rated (G.113 Table I.3 shows they matter for GSM codecs:
  their Ie rises by 2 to 19 at 10 dB C/I), so on a noisy channel the
  estimate errs high.

One E-model Bpl covers all three kinds of loss, so a muted or lost
frame counts the same as a repeated one. As a result `mos_estimate` is
a fixed, falling function of `impaired_pct`; what it adds is the
opinion scale.

An encrypted call has no estimate: trunker plays no audio for it, and
on late entry its first frames are classified from ciphertext.

**Known bias: the end-of-transmission fill (#221).** Many SRRCS
transmissions end their last LDU with a run of 1 to 8 frames that are
not speech: `FC00000000000000000000` (b0 = 252, every other chunk 0),
often after one or more `D800000000000000000000` frames (b0 = 216). The
pattern is fixed: every FC0 frame corrects exactly 15 bits, and nearly
all decode to the identical vector, which channel noise cannot produce.
TIA-102.BABA-A §7.7 reserves every b0 ≥ 208 as invalid and repeats the
previous frame for it; full-rate IMBE has no silence frame, so trunker's 216 to 219
*silence* class is a convention outside BABA-A. trunker's vocoder does
not take a silence frame's parameters as the previous frame's, so a
repeat after a D80 frame re-synthesises the last speech frame. Whether
listeners hear that tail is an open question for #221.

Today the FC0 frames count as repeated, so they count as loss in both
`impaired_pct` and `mos_estimate`, and short clean calls score low for a
protocol reason, not an RF one. As a dated example, on the rush-hour
capture decoded by round/mos e5ec5b8 (2026-12-19), the FC0 frames are
206 of the good channels' 275 impaired frames: the good channels' mean
`mos_estimate` is 3.35 with them and 3.56 without, and 40 good calls
score below 3.0 instead of 6. The weak four channels average 2.97 on the
same decode. #221 is to classify the fill as non-speech; the listener
calibration of Ie and Bpl waits for it, so the constants do not absorb
the artefact.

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
