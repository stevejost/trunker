# Scoreboard: RUSH1M

Recording 60.5 s. Decoders: trunker, op25, sdrtrunk, dsd-fme. Times on the clock of sdrtrunk (see docs/BENCHMARK.md).

## Cost

| Decoder | Version | CPU user s | CPU sys s | Cores used | x real time, one core | Channels | CPU s per channel | Wall s | Max RSS MB | Clock |
|---|---|---|---|---|---|---|---|---|---|---|
| trunker | main 78dbb46 (sha256 fa01c6d4ddac) | 7.02 | 1.74 | 0.145 | 6.9 | 23 | 0.38 | 6.35 | 23 | broadcast |
| op25 | boatbod op25 87fb375 | 98.3 | 220.16 | 5.264 | 0.2 | 23 | 13.85 | 65.9 | 1610 | wall |
| sdrtrunk | v1.1.0 | 17.2 | 1.21 | 0.304 | 3.3 | 23 | 0.8 | 60.54 | 542 | sample |
| dsd-fme | d2b36f9a6478d3c58ec261278f0fb33e16de9f6f+bench-tsbk-print | 1.96 | 0.31 | 0.038 | 26.7 | 8 | 0.28 | 60.51 | 21 | wall |

## Control channel

| Decoder | CRC-valid TSBKs | Found in trunker | Not in trunker | trunker has them all | trunker has, this lacks | Only this decoder | Time vs sdrtrunk, p90 s |
|---|---|---|---|---|---|---|---|
| trunker | 2418 | - | - | - | - | 0 | 0.029 |
| op25 | 2412 | 2412 | 0 | yes | 6 | 0 | 0.052 |
| sdrtrunk | 2413 | 2413 | 0 | yes | 5 | 0 | 0 |
| dsd-fme | 2393 | 2393 | 0 | yes | 25 | 0 | 0.058 |

## Voice

| Decoder | LDUs | Partial LDUs | Frequencies | IMBE codewords | Clean % | Mean corrected bits | Impaired % |
|---|---|---|---|---|---|---|---|
| trunker | 1779 | 6 | 22 | 16011 | 93.3 | 0.316 | 0.73 |
| op25 | 1622 | 0 | 22 | 14598 | 93.23 | 0.342 | 1 |
| sdrtrunk | 1776 | 0 | 22 | 15984 | 92.59 | 0.322 | 0.68 |
| dsd-fme | 121 | 0 | 7 | 1089 | 39.76 | 3.175 | 2.11 |

On the LDUs this decoder and trunker both recovered (same frequency, within 90 ms):

| Decoder | Shared LDUs | trunker clean % | This clean % | trunker impaired % | This impaired % |
|---|---|---|---|---|---|
| op25 | 1618 | 93.8 | 93.22 | 0.67 | 1 |
| sdrtrunk | 1776 | 93.32 | 92.59 | 0.73 | 0.68 |
| dsd-fme | - | - | - | - | - |

Complete LDUs per frequency:

| MHz | trunker | op25 | sdrtrunk | dsd-fme |
|---|---|---|---|---|
| 851.263 | 70 | 62 | 70 | 0 |
| 851.325 | 30 | 28 | 30 | 2 |
| 851.388 | 56 | 55 | 56 | 0 |
| 851.438 | 150 | 139 | 150 | 0 |
| 851.625 | 67 | 56 | 67 | 0 |
| 851.65 | 29 | 25 | 29 | 0 |
| 851.675 | 41 | 31 | 41 | 0 |
| 851.8 | 50 | 47 | 50 | 28 |
| 851.825 | 35 | 28 | 34 | 0 |
| 851.85 | 44 | 39 | 44 | 1 |
| 852.25 | 70 | 69 | 70 | 0 |
| 852.3 | 43 | 35 | 43 | 0 |
| 852.462 | 72 | 70 | 72 | 0 |
| 852.575 | 199 | 189 | 199 | 10 |
| 852.688 | 46 | 44 | 46 | 4 |
| 852.737 | 240 | 199 | 240 | 1 |
| 853.163 | 33 | 29 | 31 | 0 |
| 853.263 | 31 | 12 | 31 | 0 |
| 853.612 | 310 | 310 | 310 | 75 |
| 853.712 | 42 | 39 | 42 | 0 |
| 853.8 | 39 | 36 | 39 | 0 |
| 853.9 | 82 | 80 | 82 | 0 |

## Calls

| Decoder | Calls | With talkgroup | With source | Encrypted | Overlap a trunker call | Talkgroup agrees % | Source known to both | Source agrees % |
|---|---|---|---|---|---|---|---|---|
| trunker | 89 | 89 | 87 | 0 | - | - | - | - |
| op25 | 483 | 483 | 165 | 0 | 352 | 100 | 163 | 100 |
| sdrtrunk | 93 | 93 | 90 | 0 | 92 | 100 | 90 | 100 |
| dsd-fme | 8 | 8 | 7 | 0 | 8 | 100 | 7 | 100 |

## Transmissions

72 transmissions: voice grants that at least one decoder followed to voice (9 grants to a channel already carrying voice left out).

| Decoder | Captured | Captured % | Grant to first LDU, median s | p90 s | First LDU late % | First LDU impaired % | First LDU lost % |
|---|---|---|---|---|---|---|---|
| trunker | 72 | 100 | 0.624 | 0.675 | 0 | 11.11 | 11.11 |
| op25 | 67 | 93.06 | 0.824 | 1.153 | 64.18 | 16.42 | 68.06 |
| sdrtrunk | 71 | 98.61 | 0.626 | 0.666 | 0 | 8.45 | 9.72 |
| dsd-fme | 5 | 6.94 | - | - | - | 20 | - |
