# Scoreboard: CC

Recording 30.68 s. Decoders: trunker, op25, sdrtrunk, dsd-fme. Times on the clock of sdrtrunk (see docs/BENCHMARK.md).

## Cost

| Decoder | Version | CPU user s | CPU sys s | Cores used | x real time, one core | Channels | CPU s per channel | Wall s | Max RSS MB | Clock |
|---|---|---|---|---|---|---|---|---|---|---|
| trunker | main 78dbb46 (sha256 fa01c6d4ddac) | 0.55 | 0.15 | 0.023 | 43.8 | 1 | 0.7 | 0.7 | 23 | broadcast |
| op25 | boatbod op25 87fb375 | 4.65 | 4.21 | 0.289 | 3.5 | 1 | 8.86 | 35.92 | 146 | wall |
| sdrtrunk | v1.1.0 | 4.94 | 0.58 | 0.18 | 5.6 | 1 | 5.52 | 35.37 | 255 | sample |
| dsd-fme | d2b36f9a6478d3c58ec261278f0fb33e16de9f6f+bench-tsbk-print | 0.92 | 0.08 | 0.033 | 30.7 | 4 | 0.25 | 30.68 | 20 | wall |

## Control channel

| Decoder | CRC-valid TSBKs | Found in trunker | Not in trunker | trunker has them all | trunker has, this lacks | Only this decoder | Time vs sdrtrunk, p90 s |
|---|---|---|---|---|---|---|---|
| trunker | 1226 | - | - | - | - | 3 | 0.032 |
| op25 | 1221 | 1221 | 0 | yes | 5 | 0 | 0.028 |
| sdrtrunk | 1221 | 1221 | 0 | yes | 5 | 0 | 0 |
| dsd-fme | 701 | 701 | 0 | yes | 525 | 0 | 0.071 |

Only trunker (3): MOT_GRG_ADD_CMD 1, SCCB 1, SYNC_BCST 1. Examples:

- t 0.5647 s: MOT_GRG_ADD_CMD supergroup=3571
- t 30.6661 s: SCCB rfss_id=1 site_id=12
- t 30.6897 s: SYNC_BCST microslot=7100
