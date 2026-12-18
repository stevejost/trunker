# Scoreboard: OLD

Recording 247.67 s. Decoders: trunker, op25, sdrtrunk, dsd-fme. Times on the clock of sdrtrunk (see docs/BENCHMARK.md).

## Cost

| Decoder | Version | CPU user s | CPU sys s | Cores used | x real time, one core | Channels | CPU s per channel | Wall s | Max RSS MB | Clock |
|---|---|---|---|---|---|---|---|---|---|---|
| trunker | main 808a962 (sha256 00f9c6d63fe7) | 10.85 | - | 0.044 | 22.8 | 16 | 0.68 | 11 | - | broadcast |
| op25 | boatbod op25 87fb375 | 107.46 | 214.64 | 1.301 | 0.8 | 19 | 16.95 | 253.07 | 218 | wall |
| sdrtrunk | v1.1.0 | 18.56 | 1.74 | 0.082 | 12.2 | 19 | 1.07 | 249.83 | 302 | sample |
| dsd-fme | d2b36f9a6478d3c58ec261278f0fb33e16de9f6f+bench-tsbk-print | 8.28 | 1.06 | 0.038 | 26.5 | 18 | 0.52 | 247.68 | 23 | wall |

## Control channel

| Decoder | CRC-valid TSBKs | Found in trunker, in order | Not in trunker | trunker has them all | trunker has, this lacks | Only this decoder | Time vs sdrtrunk, p90 s |
|---|---|---|---|---|---|---|---|
| trunker | 9906 | - | - | - | - | 0 | 0.033 |
| op25 | 9900 | 9900 | 0 | yes | 6 | 0 | 0.029 |
| sdrtrunk | 9891 | 9888 | 3 | no | 18 | 3 | 0 |
| dsd-fme | 8863 | 8863 | 0 | yes | 1043 | 0 | 0.06 |

Only sdrtrunk (3): IDEN_UP_TDMA 2, RFSS_STS_BCST 1. Examples:

- t 16.9684 s: RFSS_STS_BCST channel=215 rfss_id=1 site_id=12 system_id=0x5F2
- t 74.719 s: IDEN_UP_TDMA identifier=2
- t 238.069 s: IDEN_UP_TDMA identifier=5

## Voice

| Decoder | LDUs | Partial LDUs | Frequencies | IMBE codewords | Clean % | Mean corrected bits | Impaired % |
|---|---|---|---|---|---|---|---|
| trunker | 1292 | 0 | 15 | 11628 | 94.21 | 0.376 | 1.41 |
| op25 | 941 | 0 | 18 | 8469 | 94.43 | 0.356 | 1.28 |
| sdrtrunk | 1523 | 0 | 18 | 13707 | 94.56 | 0.344 | 1.28 |
| dsd-fme | 634 | 0 | 17 | 5706 | 74.48 | 1.028 | 0.77 |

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
| 851.8 | 50 | 32 | 50 | 27 |
| 851.825 | 71 | 55 | 70 | 10 |
| 851.85 | 152 | 97 | 150 | 1 |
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
| sdrtrunk | 99 | 99 | 99 | 0 | 65 | 100 | 65 | 98.46 |
| dsd-fme | 28 | 26 | 24 | 0 | 23 | 86.96 | 19 | 94.74 |

## Transmissions

71 transmissions: voice grants that at least one decoder followed to voice (4 grants to a channel already carrying voice left out).

| Decoder | Captured | Captured % | Grant to first LDU, median s | p90 s | First LDU late % | First LDU impaired % | First LDU lost % |
|---|---|---|---|---|---|---|---|
| trunker | 60 | 84.51 | 0.617 | 0.677 | 0 | 1.67 | 16.9 |
| op25 | 47 | 66.2 | 0.81 | 0.981 | 76.6 | 2.13 | 84.51 |
| sdrtrunk | 71 | 100 | 0.617 | 0.674 | 2.82 | 1.41 | 4.23 |
| dsd-fme | 21 | 29.58 | 0.568 | 1.2 | 23.81 | 9.52 | 77.46 |
