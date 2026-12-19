# Voice Quality Metrics (`--quality`)

`p25 trunk --quality` reports how good each call sounded and why. `p25 cc
--quality` reports the control channel's signal figures. Without the flag,
the output does not change at all.

The figures fall in two groups:

- **What the listener hears.** Every IMBE frame is sorted by the vocoder's
  own repeat and mute rules (TIA-102.BABA, equations 96 to 98) as clean,
  corrected, repeated, muted or silence. Frames that never decoded are
  counted as lost. The transmitter's end-of-transmission fill is counted
  apart, as fill, and in no other figure (see
  [below](#the-end-of-transmission-fill-221)). The frames it sends in
  place of speech mid-transmission are counted apart too, as source
  erasures: loss for the listener, not for the receiver (see
  [below](#source-erasures-224)).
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
| `vf` | Voice frames decoded, source erasures included, fill excluded. |
| `impaired` | Share of the frames that were impaired (see below). |
| `snr` | SNR estimate. |
| `worst` | The channel with the highest impaired share, among channels expecting at least 100 frames. |

A dash means there was nothing to measure.

## `call_quality`

```jsonl
{"type":"call_quality","call_id":12,"frequency":851.625,"talkgroup":3277,"source":1001,"encrypted":false,"grant_options":{"service_options":4,"emergency":false,"encrypted":false,"duplex":false,"packet":false,"priority":4},"frames_expected":640,"clean":300,"corrected":250,"repeated":40,"muted":0,"silence":2,"fill":3,"source_erasure":0,"lost":48,"clean_pct":46.88,"corrected_pct":39.06,"repeated_pct":6.25,"muted_pct":0.0,"lost_pct":7.5,"impaired_pct":13.75,"corrected_bits_mean":1.66,"fec_ber_pct":1.21,"symbols":1000,"evm_pct":23.56,"evm_db":-12.6,"phase_error_rms_deg":13.5,"deviation_error_rms_hz":null,"snr_est_db":14.1,"power_dbfs":-40.0,"sync_losses":4,"ldus_missed":5,"mos_estimate":1.5}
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
| `frames_expected` | frames | Decoded (source erasures included) plus lost, fill excluded. One frame is 20 ms of audio. |
| `clean` | frames | Decoded with no bit errors corrected. |
| `corrected` | frames | FEC corrected some bit errors, and the vocoder played the frame. |
| `repeated` | frames | The vocoder repeats the previous frame instead. This happens when the frame is invalid (b0 is not 0 to 207, or 216 to 219), or when it has too many errors (e0 ≥ 2 and eT ≥ 10 + 40·εR). The listener hears a stutter. A run of the transmitter's `FC0` vector that is proven neither the end-of-transmission fill nor a source erasure stays here, but trunker plays it as silence (see [Playback](#the-end-of-transmission-fill-221)): for those frames the figure counts source loss, not a heard repeat. |
| `muted` | frames | Muted, because the error rate εR is above 0.0875. |
| `silence` | frames | Silence frames: b0 is 216 to 219, the values TIA-102.BAAA-B §3 reserves to encode silence. Not damage. |
| `fill` | frames | The transmitter's end-of-transmission fill (#221): decoded, but not speech, so it is in no other count or figure, including `frames_expected`, the percentages, `corrected_bits_mean`, `fec_ber_pct` and `mos_estimate`. See [below](#the-end-of-transmission-fill-221). |
| `source_erasure` | frames | The transmitter's `FC0` vector sent in place of voice, with a clean voice frame after it (#224): received as sent, so not in `repeated` or `impaired_pct`, but no speech for the listener, so loss in `mos_estimate`. In `frames_expected`. See [below](#source-erasures-224). |
| `lost` | frames | Never decoded. A frame is lost when its whole LDU was missed between two LDUs of one transmission. It is also lost when its LDU ended before all 9 frames decoded, through a Golay failure or lost sync. LDUs missed before a transmission's first decoded LDU or after its last one are not counted, nor is a final partial LDU when the call ends by timeout with no terminator or next NID. So `lost` is a lower bound, most of all on weak channels. |
| `*_pct` | % | Each count above as a share of `frames_expected` (2 decimals). |
| `impaired_pct` | % | (repeated + muted + lost) / frames_expected: what the receive path damaged or lost. Source erasures arrived as sent, so they are not in it. This is the headline figure. |
| `corrected_bits_mean` | bits | Bit errors corrected per decoded frame. The fill and the source erasures' own corrected bits (15 per `FC0` frame, not channel errors) are excluded. |
| `fec_ber_pct` | % | Corrected bits over the protected bits of the decoded frames (137 per frame), fill and source erasures' own bits excluded as above. |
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

1. **Loss** Ppl, in percent: repeated, muted and lost frames and source
   erasures over the frames expected. That is `impaired_pct` plus the
   source erasures' share.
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
- *Source erasures* are lost: they arrived, but carry no voice in the
  middle of a transmission (see below). They are no fault of the
  receiver, which is why `impaired_pct` leaves them out.
- *Fill* frames count neither way: they are not part of the speech
  sent (see below).
- *Clean*, *corrected* and *silence* frames are received. A corrected
  frame decodes as sent, except for errors in the 7 unprotected bits and
  beyond what the codes correct; the vocoder's own repeat rule catches
  frames with many errors. The residual errors of the frames it plays
  are not rated (G.113 Table I.3 shows they matter for GSM codecs:
  their Ie rises by 2 to 19 at 10 dB C/I), so on a noisy channel the
  estimate errs high.

One E-model Bpl covers all four kinds of loss, so a muted or lost
frame or a source erasure counts the same as a repeated one. As a
result `mos_estimate` is a fixed, falling function of the loss share
(`impaired_pct` plus the source erasures' share); what it adds is the
opinion scale.

An encrypted call has no estimate: trunker plays no audio for it, and
on late entry its first frames are classified from ciphertext.

## The end-of-transmission fill (#221)

A transmitter completes the last LDU of a transmission by "encoding
silence for the voice" (TIA-102.BAAA-B §7.2.3), then sends the
terminator. SRRCS mostly does that with ordinary low-level voice frames,
but 15 to 35% of its clear transmissions in our recordings end with
fixed vectors instead: zero to two `D800000000000000000000` frames (b0 =
216, a BAAA-B §3 silence value; a clean encoding, nearly always received
with no bit errors), then usually `FC00000000000000000000` frames (b0 =
252), up to the LDU's ninth frame. Some tails are `D80` only.
The `FC0` frame's received bits are identical on every recording and are
no IMBE codeword: they decode to this vector with every Golay and
Hamming word at its correction limit, 15 bits, every time. Channel noise
cannot do that; it is a pattern the transmitter sends. b0 = 252 is
reserved in BAAA-B §3 and invalid in TIA-102.BABA-A §6.1, so the vocoder
repeats the previous frame for it (BABA-A §7.7), and the classifier
counted every `FC0` frame as repeated: as loss.

**The rule.** trunker counts a run of these two exact vectors as `fill`
only when it is proven to be the end-of-transmission fill:

- every frame of the run is one of the two vectors after FEC, in a clear
  transmission, in any order (both are non-speech, so the rule does not
  check that the `D80` frames come first);
- the run ends at the ninth frame of an LDU that decoded all 9 frames;
- the next NID is a terminator (TDU or TDULC) that decoded, one LDU
  period after that LDU's NID, so no LDU was missed in between.

Only the part of a run in that last LDU is fill: BAAA-B §7.2.3 has the
transmitter complete the current LDU, so fill vectors in an earlier LDU
are outside it and unproven. A run that began in an earlier LDU (and
reached its ninth frame) keeps that part as counted. Only the source
erasure proof (below) takes a run across LDUs. None of the three
recordings has a run that crosses an LDU into a terminator.

The frames are counted as usual as they arrive. The terminator moves
them out of `repeated`, `silence` (and `muted`) and their corrected bits
out of `corrected_bits`, into `fill`; the vocoder error rate εR is set
back to its value before the run. A run the proof does not reach stays
as it was counted: one followed by more speech, one in an LDU that lost
a frame, one before a missed LDU or no terminator, and the part of a run
before a frame noise turned into another vector (see
[below](#tails-split-by-a-damaged-fill-frame-225)). A run followed by
more speech is a source erasure if it qualifies (see below), or stays
as counted. So the rule never hides RF loss; it can only leave some
fill counted as loss.

Only the two measured vectors are listed. Other systems may fill
differently (with the BABA-A erasure, b0 = 240, or other values), and
those frames are counted as before.

**Playback.** Fed to the vocoder as they are, the fill frames make it
repeat the last speech frame: a talker cut off mid-word buzzed on for up
to 160 ms, sometimes louder than the word. Every fill frame is now
decoded as the IMBE silence frame `040CFD7BFB7DF27B3D9E44`, the one
SRRCS ends most of its other transmissions with, so the vocoder's own
overlap-add fades the last speech frame out within 20 ms with no step.
Playback cannot look ahead, so this also applies to the rare runs in
mid-transmission (50 frames in 4 calls of the rush-hour capture), where
the transmitter sent no voice: they play as silence where BABA-A §7.7
would repeat (decided on #221). The quality figures count those as
source erasures (below).

The vocoder decides each frame with the classifier's own repeat and mute
rules and updates εR on every frame it decodes, as BABA-A Eq 96
specifies (#150). A substituted silence frame was not received, so it
leaves the vocoder's εR where it was, as the terminator's proof (or the
speech after a source erasure) leaves the classifier's: a proven run
changes neither. Their εR can still
differ, and with it which frames are `repeated` or `muted`:

- after a fill run the proof does not reach, the classifier's εR
  includes the run's corrected bits and the vocoder's does not; the gap
  decays by Eq 96's factor of 0.95 per frame;
- voice frames before the channel's first good NID (carrier
  acquisition), which the vocoder never decodes, move only the
  classifier's εR.

**Effect**, on the decodes of round/imbe-tail (2026-12-19) against
9bfab6f (the decoder on main 09a9ad1). Every other line is
byte-identical.

| Recording | Fill frames (were repeated / silence) | Clear calls' mean `mos_estimate` | Calls below 3.0 | Impaired share of clear calls |
|---|---|---|---|---|
| Rush hour (304 s) | 302 (227 / 75) | 3.29 → 3.47 | 69 → 32 | 0.93 → 0.53% |
| RUSH1M (61 s) | 35 (22 / 13) | 3.33 → 3.38 | 17 → 14 | 0.87 → 0.73% |
| OLD | 98 (75 / 23) | 3.12 → 3.50 | 20 → 4 | 1.53 → 0.89% |

Still counted as repeated on the rush-hour capture: 19 `FC0` frames in
tails split by a corrupted fill frame (see below). The 50 in
mid-transmission runs are now source erasures. The listener calibration
of Ie and Bpl (#136) should be fitted on figures with the fill
excluded.

## Source erasures (#224)

SRRCS also sends the `FC0` vector in the middle of a transmission, in
place of voice frames: single frames and short runs (1 to 10 frames)
between clean frames. On the rush-hour capture there are 50 such frames
in 20 runs in 4 clear calls, all on clean channels (851.05, 851.325,
851.75 and 852.3; 2.0 to 3.9° phase error), and every frame next to them
decoded with no bit errors. On RUSH1M there are 3 frames in 2 runs
(851.2625), on OLD none.

What the rule below proves is that the transmission went on after the
run. It does not prove that the talker was speaking: the IMBE silence
frame `040CFD7BFB7DF27B3D9E44` (b0 = 6) qualifies as the clean frame
too. On the rush-hour capture none of the 20 runs is followed by the
silence frame, and the speech frames either side often decode to nearly
the same u_0, which carries the pitch (0x195, then the `FC0` frame, then
0x197): there the talker was speaking, and the frames were most likely
lost before the transmitter, on the subscriber's uplink or the
infrastructure's links, with the vector sent in their place. On RUSH1M
one of the 2 runs (2 frames) is followed by the silence frame. Either
way the frames are not RF damage: each is the `FC0` pattern, received
bit for bit. Of the 86,951 voice frames of the three recordings, the 399
that decode to the exact vector are all the received pattern itself, 0
bits off; 16 more lie 1 to 9 bits off (`FC0` frames with bit errors,
see #225 below), one 24 bits off, and every other frame 48 or more.

The spec has no mid-transmission fill. b0 = 252 is reserved (BAAA-B
§3) and invalid (BABA-A §7.7, which repeats the previous frame for it),
and BABA-A §17 (Table 21) uses an invalid frame (b0 = 240, the rest
zero) for the same purpose when it converts a half-rate erasure to full
rate: a frame the source never had. So these frames are the
transmitter's erasures, and the listener gets no voice in their place,
whatever the receiver.

**The rule.** A run of `FC0` frames counts as `source_erasure` when:

- every frame of the run is the exact `FC0` vector after FEC, in a
  clear transmission (a `D80` silence frame in the run makes it not
  one: `D80` is silence, already no loss);
- the next voice frame is clean: a pitch b0 (0 to 207, which the IMBE
  silence frame's 6 is too) and no corrected bits. A fill frame damaged
  by noise keeps most of its words at their correction limit, so it does
  not decode clean;
- no NID but an LDU's comes between them, and the run's LDUs decoded
  all 9 frames and followed each other one LDU period apart, so the
  speech is the same transmission's and no frame was lost between.

The clean frame moves the run's frames out of `repeated` and their
corrected bits out of `corrected_bits`, and sets εR back to its value
before the run, as playback, which never fed the run to the vocoder,
left it. A run that does not qualify (followed by a corrected, silence
or damaged frame, or by a missed LDU, a lost frame or a terminator)
stays as counted, or is the end-of-transmission fill.

**Effect**, on the decodes of round/fill-edges against 5dba78a (the
decoder on main d981dc2). Every line but the quality lines is
byte-identical, and in those only `source_erasure` (new) and the four
calls' and channels' `repeated`, `repeated_pct`, `impaired_pct`,
`corrected_bits_mean` and `fec_ber_pct` change. `mos_estimate` does not
change: it counted those frames as loss before, as repeated, and still
does.

| Recording | Source erasures | Channels (impaired %) | Impaired share of clear calls |
|---|---|---|---|
| Rush hour (304 s) | 50 in 4 calls | 851.05 0.57 → 0, 851.325 0.24 → 0, 851.75 0.18 → 0, 852.3 0.53 → 0 | 0.534 → 0.445% |
| RUSH1M (61 s) | 3 in 2 calls | 851.2625 0.48 → 0 | 0.731 → 0.712% |
| OLD | 0 | none | 0.892% unchanged |

With them out, every rush-hour channel with less than 5° phase error
reads 0.0% impaired; the impaired share is left on the six channels
with 6.2 to 11° phase error. That share is an upper bound on their RF
loss: the rule needs a clean frame after the run, so on a weak channel
a source erasure followed by a corrected frame, or itself damaged, stays
counted as repeated.

## Tails split by a damaged fill frame (#225)

The `FC0` frame is fragile: each of its seven codewords is received at
its correction limit (3 bits off in each Golay word, 1 in each Hamming
word), so one channel bit error almost anywhere in the frame moves a
word to another codeword and the frame no longer decodes to the vector.
On the rush-hour capture 8 fill runs are split this way (25 frames, 19
of them `FC0`), on RUSH1M 2 (6 frames), on OLD none. Of the 12 odd
frames after them, 11 are `FC0` frames 1 to 6 bits from the pattern
(all other frames lie 24 or more bits from it, see above) that decode
with every word at its limit, like the vector itself; one is a `D80`
frame with one word moved by noise. Where the moved word is u_0, the PN
sequence of u_1 to u_6 changes with it, and the frame decodes to
unrelated values.

The exact frames before the split stay counted as classified (`FC0` as
repeated, `D80` as silence). They are not RF damage, but which of two
things they are cannot be proven from the decode:

- if the odd frame is a damaged `FC0`, they are end-of-transmission
  fill, in no figure;
- if it is a damaged speech frame, they are a source erasure, loss in
  `mos_estimate`. Single speech frames between `FC0` frames do occur in
  the transmissions with source erasures.

The decoded frame cannot tell the two apart: its error counts (every
word at its limit) are also what about half of all random words give.
Only its received bits' distance from the `FC0` pattern can, and the
frame decoder does not keep the received bits. Moving them to `fill`
on a guess would hide a source erasure from `mos_estimate` if the guess
were wrong, so they stay as counted (#225).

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
