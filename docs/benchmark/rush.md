# Scoreboard: RUSH

Recording 303.86 s. Decoders: trunker, op25, sdrtrunk, dsd-fme. Times on the clock of sdrtrunk (see docs/BENCHMARK.md).

## Cost

| Decoder | Version | CPU user s | CPU sys s | Cores used | x real time, one core | Channels | CPU s per channel | Wall s | Max RSS MB | Clock |
|---|---|---|---|---|---|---|---|---|---|---|
| trunker | main 78dbb46 (sha256 fa01c6d4ddac) | 29.89 | 7.53 | 0.123 | 8.1 | 24 | 1.56 | 28.74 | 23 | broadcast |
| op25 | boatbod op25 87fb375 | 361.05 | 810.4 | 3.855 | 0.3 | 24 | 48.81 | 309.37 | 7190 | wall |
| sdrtrunk | v1.1.0 | 55.74 | 5.36 | 0.201 | 5 | 24 | 2.55 | 283.33 | 555 | sample |
| dsd-fme | d2b36f9a6478d3c58ec261278f0fb33e16de9f6f+bench-tsbk-print | 10.7 | 1.23 | 0.039 | 25.5 | 15 | 0.8 | 303.87 | 23 | wall |

## Control channel

| Decoder | CRC-valid TSBKs | Found in trunker | Not in trunker | trunker has them all | trunker has, this lacks | Only this decoder | Time vs sdrtrunk, p90 s |
|---|---|---|---|---|---|---|---|
| trunker | 12151 | - | - | - | - | 0 | 0.029 |
| op25 | 12150 | 12150 | 0 | yes | 1 | 0 | 0.058 |
| sdrtrunk | 12148 | 12148 | 0 | yes | 3 | 0 | 0 |
| dsd-fme | 11302 | 11302 | 0 | yes | 849 | 0 | 0.059 |

## Voice

| Decoder | LDUs | Partial LDUs | Frequencies | IMBE codewords | Clean % | Mean corrected bits | Impaired % |
|---|---|---|---|---|---|---|---|
| trunker | 6591 | 2 | 23 | 59319 | 95.67 | 0.233 | 0.78 |
| op25 | 6066 | 0 | 23 | 54594 | 95.78 | 0.25 | 1 |
| sdrtrunk | 6588 | 0 | 23 | 59292 | 95.28 | 0.233 | 0.76 |
| dsd-fme | 860 | 0 | 14 | 7740 | 68.66 | 1.473 | 1.07 |

On the LDUs this decoder and trunker both recovered (same frequency, within 90 ms):

| Decoder | Shared LDUs | trunker clean % | This clean % | trunker impaired % | This impaired % |
|---|---|---|---|---|---|
| op25 | 6012 | 95.83 | 95.8 | 0.76 | 1 |
| sdrtrunk | 6587 | 95.67 | 95.28 | 0.78 | 0.76 |
| dsd-fme | - | - | - | - | - |

Complete LDUs per frequency:

| MHz | trunker | op25 | sdrtrunk | dsd-fme |
|---|---|---|---|---|
| 851.05 | 255 | 232 | 255 | 26 |
| 851.263 | 217 | 199 | 217 | 47 |
| 851.325 | 554 | 533 | 554 | 298 |
| 851.388 | 362 | 342 | 362 | 0 |
| 851.438 | 282 | 251 | 282 | 19 |
| 851.625 | 571 | 543 | 570 | 35 |
| 851.65 | 171 | 162 | 171 | 1 |
| 851.75 | 242 | 223 | 242 | 5 |
| 851.8 | 234 | 222 | 234 | 0 |
| 851.825 | 299 | 264 | 298 | 9 |
| 851.85 | 88 | 83 | 87 | 0 |
| 852.25 | 191 | 177 | 191 | 0 |
| 852.3 | 438 | 418 | 438 | 42 |
| 852.462 | 154 | 145 | 154 | 68 |
| 852.575 | 274 | 247 | 274 | 60 |
| 852.688 | 405 | 369 | 405 | 184 |
| 852.737 | 250 | 207 | 250 | 0 |
| 853.163 | 292 | 248 | 292 | 0 |
| 853.263 | 159 | 137 | 159 | 0 |
| 853.612 | 339 | 305 | 339 | 60 |
| 853.712 | 267 | 249 | 267 | 0 |
| 853.8 | 319 | 306 | 319 | 6 |
| 853.9 | 228 | 204 | 228 | 0 |

## Calls

| Decoder | Calls | With talkgroup | With source | Encrypted | Overlap a trunker call | Talkgroup agrees % | Source known to both | Source agrees % |
|---|---|---|---|---|---|---|---|---|
| trunker | 331 | 331 | 327 | 11 | - | - | - | - |
| op25 | 1894 | 1894 | 766 | 11 | 1506 | 91.9 | 760 | 99.74 |
| sdrtrunk | 341 | 341 | 338 | 11 | 341 | 100 | 338 | 99.11 |
| dsd-fme | 32 | 30 | 20 | 1 | 32 | 81.25 | 20 | 100 |

## Transmissions

292 transmissions: voice grants that at least one decoder followed to voice (23 grants to a channel already carrying voice left out).

| Decoder | Captured | Captured % | Grant to first LDU, median s | p90 s | First LDU late % | First LDU impaired % | First LDU lost % |
|---|---|---|---|---|---|---|---|
| trunker | 292 | 100 | 0.635 | 0.693 | 0 | 1.71 | 1.71 |
| op25 | 280 | 95.89 | 0.815 | 1.114 | 64.29 | 2.86 | 66.78 |
| sdrtrunk | 292 | 100 | 0.633 | 0.686 | 0.68 | 2.74 | 3.08 |
| dsd-fme | 20 | 6.85 | - | - | - | 10 | - |
