# Scoreboard: OLD

Recording 247.67 s. Decoders: trunker, op25, sdrtrunk, dsd-fme. Times on the clock of sdrtrunk (see docs/BENCHMARK.md).

Note: OP25's voice and transmission figures here are dominated by a capture artefact. Two OP25 voice receivers are sent to grants outside this 2.4 MHz recording; the tune fails and each receiver and its talkgroup stay stuck for the rest of the run, so OP25 never follows those talkgroups (3769 and 3577) again. They carry about a third of the voice. trunker skips the three band-edge channels: they lie within 250 kHz of the band edge, where the RTL-SDR folds in channels from beyond the other edge. See docs/BENCHMARK.md.

## Cost

| Decoder | Version | CPU user s | CPU sys s | Cores used | x real time, one core | Channels | CPU s per channel | Wall s | Max RSS MB | Clock |
|---|---|---|---|---|---|---|---|---|---|---|
| trunker | main 78dbb46 (sha256 fa01c6d4ddac) | 9.64 | 2.68 | 0.05 | 20.1 | 16 | 0.77 | 10.59 | 23 | broadcast |
| op25 | boatbod op25 87fb375 | 107.46 | 214.64 | 1.301 | 0.8 | 19 | 16.95 | 253.07 | 218 | wall |
| sdrtrunk | v1.1.0 | 19.83 | 2.59 | 0.091 | 11 | 19 | 1.18 | 249.87 | 270 | sample |
| dsd-fme | d2b36f9a6478d3c58ec261278f0fb33e16de9f6f+bench-tsbk-print | 8.28 | 1.06 | 0.038 | 26.5 | 18 | 0.52 | 247.68 | 23 | wall |

## Control channel

| Decoder | CRC-valid TSBKs | Found in trunker | Not in trunker | trunker has them all | trunker has, this lacks | Only this decoder | Time vs sdrtrunk, p90 s |
|---|---|---|---|---|---|---|---|
| trunker | 9906 | - | - | - | - | 0 | 0.034 |
| op25 | 9900 | 9900 | 0 | yes | 6 | 0 | 0.028 |
| sdrtrunk | 9878 | 9878 | 0 | yes | 28 | 0 | 0 |
| dsd-fme | 8863 | 8863 | 0 | yes | 1043 | 0 | 0.062 |

## Voice

| Decoder | LDUs | Partial LDUs | Frequencies | IMBE codewords | Clean % | Mean corrected bits | Impaired % |
|---|---|---|---|---|---|---|---|
| trunker | 1292 | 0 | 15 | 11628 | 94.45 | 0.362 | 1.34 |
| op25 | 941 | 0 | 18 | 8469 | 94.43 | 0.356 | 1.28 |
| sdrtrunk | 1519 | 0 | 18 | 13671 | 94.7 | 0.333 | 1.21 |
| dsd-fme | 634 | 0 | 17 | 5706 | 74.48 | 1.028 | 0.77 |

On the LDUs this decoder and trunker both recovered (same frequency, within 90 ms):

| Decoder | Shared LDUs | trunker clean % | This clean % | trunker impaired % | This impaired % |
|---|---|---|---|---|---|
| op25 | 785 | 94.39 | 93.4 | 1.25 | 1.44 |
| sdrtrunk | 1284 | 94.63 | 93.82 | 1.32 | 1.38 |
| dsd-fme | - | - | - | - | - |

Complete LDUs per frequency:

| MHz | trunker | op25 | sdrtrunk | dsd-fme |
|---|---|---|---|---|
| 851.263 | 0 | 3 | 28 | 8 |
| 851.325 | 0 | 86 | 138 | 109 |
| 851.388 | 0 | 67 | 69 | 44 |
| 851.438 | 52 | 43 | 52 | 13 |
| 851.625 | 95 | 4 | 95 | 49 |
| 851.65 | 70 | 66 | 70 | 13 |
| 851.675 | 37 | 18 | 37 | 0 |
| 851.75 | 81 | 19 | 81 | 42 |
| 851.8 | 50 | 32 | 49 | 27 |
| 851.825 | 71 | 55 | 70 | 10 |
| 851.85 | 152 | 97 | 147 | 1 |
| 852.25 | 56 | 51 | 56 | 9 |
| 852.3 | 170 | 165 | 170 | 130 |
| 852.462 | 112 | 18 | 112 | 47 |
| 852.575 | 36 | 35 | 36 | 24 |
| 852.688 | 120 | 115 | 120 | 79 |
| 853.163 | 46 | 41 | 45 | 3 |
| 853.263 | 144 | 26 | 144 | 26 |

## Calls

| Decoder | Calls | With talkgroup | With source | Encrypted | Overlap a trunker call | Talkgroup agrees % | Source known to both | Source agrees % |
|---|---|---|---|---|---|---|---|---|
| trunker | 63 | 63 | 63 | 0 | - | - | - | - |
| op25 | 330 | 330 | 123 | 0 | 219 | 85.84 | 104 | 99.04 |
| sdrtrunk | 99 | 99 | 98 | 0 | 65 | 100 | 65 | 98.46 |
| dsd-fme | 28 | 26 | 24 | 0 | 23 | 86.96 | 19 | 94.74 |

## Transmissions

71 transmissions: voice grants that at least one decoder followed to voice (4 grants to a channel already carrying voice left out).

| Decoder | Captured | Captured % | Grant to first LDU, median s | p90 s | First LDU late % | First LDU impaired % | First LDU lost % |
|---|---|---|---|---|---|---|---|
| trunker | 60 | 84.51 | 0.617 | 0.677 | 0 | 0 | 15.49 |
| op25 | 47 | 66.2 | 0.81 | 0.981 | 76.6 | 2.13 | 84.51 |
| sdrtrunk | 71 | 100 | 0.624 | 0.685 | 5.63 | 0 | 5.63 |
| dsd-fme | 21 | 29.58 | - | - | - | 9.52 | - |
