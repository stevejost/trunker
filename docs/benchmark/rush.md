# Scoreboard: RUSH

Recording 303.86 s. Decoders: trunker, op25, sdrtrunk, dsd-fme. Times on the clock of sdrtrunk (see docs/BENCHMARK.md).

## Cost

| Decoder | Version | CPU user s | CPU sys s | Cores used | x real time, one core | Channels | CPU s per channel | Wall s | Max RSS MB | Clock |
|---|---|---|---|---|---|---|---|---|---|---|
| trunker | main 808a962 (sha256 00f9c6d63fe7) | 30.04 | - | 0.099 | 10.1 | 24 | 1.25 | 28.82 | - | broadcast |
| op25 | boatbod op25 87fb375 | 361.05 | 810.4 | 3.855 | 0.3 | 24 | 48.81 | 309.37 | 7190 | wall |
| sdrtrunk | v1.1.0 | 51.46 | 3.75 | 0.182 | 5.5 | 24 | 2.3 | 283.28 | 501 | sample |
| dsd-fme | d2b36f9a6478d3c58ec261278f0fb33e16de9f6f+bench-tsbk-print | 10.7 | 1.23 | 0.039 | 25.5 | 15 | 0.8 | 303.87 | 23 | wall |

## Control channel

| Decoder | CRC-valid TSBKs | Found in trunker, in order | Not in trunker | trunker has them all | trunker has, this lacks | Only this decoder | Time vs sdrtrunk, p90 s |
|---|---|---|---|---|---|---|---|
| trunker | 12151 | - | - | - | - | 0 | 0.029 |
| op25 | 12150 | 12150 | 0 | yes | 1 | 0 | 0.058 |
| sdrtrunk | 12148 | 12148 | 0 | yes | 3 | 0 | 0 |
| dsd-fme | 11302 | 11302 | 0 | yes | 849 | 0 | 0.058 |

## Voice

| Decoder | LDUs | Partial LDUs | Frequencies | IMBE codewords | Clean % | Mean corrected bits | Impaired % |
|---|---|---|---|---|---|---|---|
| trunker | 6582 | 14 | 23 | 59238 | 95.58 | 0.243 | 0.85 |
| op25 | 6066 | 0 | 23 | 54594 | 95.78 | 0.25 | 1 |
| sdrtrunk | 6590 | 0 | 23 | 59310 | 95.22 | 0.237 | 0.79 |
| dsd-fme | 860 | 0 | 14 | 7740 | 68.66 | 1.473 | 1.07 |

Complete LDUs per frequency:

| MHz | trunker | op25 | sdrtrunk | dsd-fme |
|---|---|---|---|---|
| 851.05 | 255 | 232 | 255 | 26 |
| 851.263 | 217 | 199 | 217 | 47 |
| 851.325 | 553 | 533 | 554 | 298 |
| 851.388 | 362 | 342 | 362 | 0 |
| 851.438 | 282 | 251 | 282 | 19 |
| 851.625 | 570 | 543 | 570 | 35 |
| 851.65 | 171 | 162 | 171 | 1 |
| 851.75 | 242 | 223 | 242 | 5 |
| 851.8 | 233 | 222 | 234 | 0 |
| 851.825 | 298 | 264 | 298 | 9 |
| 851.85 | 88 | 83 | 88 | 0 |
| 852.25 | 191 | 177 | 191 | 0 |
| 852.3 | 437 | 418 | 438 | 42 |
| 852.462 | 154 | 145 | 154 | 68 |
| 852.575 | 274 | 247 | 274 | 60 |
| 852.688 | 404 | 369 | 405 | 184 |
| 852.737 | 249 | 207 | 250 | 0 |
| 853.163 | 292 | 248 | 292 | 0 |
| 853.263 | 159 | 137 | 160 | 0 |
| 853.612 | 338 | 305 | 339 | 60 |
| 853.712 | 266 | 249 | 267 | 0 |
| 853.8 | 319 | 306 | 319 | 6 |
| 853.9 | 228 | 204 | 228 | 0 |

## Calls

| Decoder | Calls | With talkgroup | With source | Encrypted | Overlap a trunker call | Talkgroup agrees % | Source known to both | Source agrees % |
|---|---|---|---|---|---|---|---|---|
| trunker | 331 | 331 | 327 | 11 | - | - | - | - |
| op25 | 1894 | 1894 | 766 | 11 | 1506 | 91.9 | 760 | 99.74 |
| sdrtrunk | 346 | 344 | 341 | 11 | 343 | 100 | 340 | 99.12 |
| dsd-fme | 32 | 30 | 20 | 1 | 32 | 81.25 | 20 | 100 |

## Transmissions

292 transmissions: voice grants that at least one decoder followed to voice (23 grants to a channel already carrying voice left out).

| Decoder | Captured | Captured % | Grant to first LDU, median s | p90 s | First LDU late % | First LDU impaired % | First LDU lost % |
|---|---|---|---|---|---|---|---|
| trunker | 292 | 100 | 0.636 | 0.693 | 0 | 2.05 | 2.05 |
| op25 | 280 | 95.89 | 0.815 | 1.114 | 63.21 | 2.86 | 66.1 |
| sdrtrunk | 292 | 100 | 0.634 | 0.688 | 0.68 | 2.74 | 3.08 |
| dsd-fme | 20 | 6.85 | 0.65 | 1.043 | 25 | 10 | 95.55 |
