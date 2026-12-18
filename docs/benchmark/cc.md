# Scoreboard: CC

Recording 30.68 s. Decoders: trunker, op25, sdrtrunk, dsd-fme. Times on the clock of sdrtrunk (see docs/BENCHMARK.md).

## Cost

| Decoder | Version | CPU user s | CPU sys s | Cores used | x real time, one core | Channels | CPU s per channel | Wall s | Max RSS MB | Clock |
|---|---|---|---|---|---|---|---|---|---|---|
| trunker | main 808a962 (sha256 00f9c6d63fe7) | 0.48 | - | 0.016 | 64.2 | 1 | 0.48 | 0.51 | - | broadcast |
| op25 | boatbod op25 87fb375 | 4.65 | 4.21 | 0.289 | 3.5 | 1 | 8.86 | 35.92 | 146 | wall |
| sdrtrunk | v1.1.0 | 5.08 | 0.55 | 0.184 | 5.4 | 1 | 5.63 | 35.49 | 269 | sample |
| dsd-fme | d2b36f9a6478d3c58ec261278f0fb33e16de9f6f+bench-tsbk-print | 0.92 | 0.08 | 0.033 | 30.7 | 4 | 0.25 | 30.68 | 20 | wall |

## Control channel

| Decoder | CRC-valid TSBKs | Found in trunker, in order | Not in trunker | trunker has them all | trunker has, this lacks | Only this decoder | Time vs sdrtrunk, p90 s |
|---|---|---|---|---|---|---|---|
| trunker | 1226 | - | - | - | - | 2 | 0.035 |
| op25 | 1221 | 1221 | 0 | yes | 5 | 0 | 0.028 |
| sdrtrunk | 1219 | 1219 | 0 | yes | 7 | 0 | 0 |
| dsd-fme | 701 | 701 | 0 | yes | 525 | 0 | 0.066 |

Only trunker (2): MOT_GRG_ADD_CMD 1, SYNC_BCST 1. Examples:

- t 0.0832 s: MOT_GRG_ADD_CMD supergroup=3571
- t 30.6831 s: SYNC_BCST microslot=7100
