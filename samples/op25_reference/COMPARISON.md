# OP25 reference comparison (superseded)

The head-to-head benchmark against OP25, SDRTrunk and DSD-FME replaces this
comparison. Its method is in [docs/BENCHMARK.md](../../docs/BENCHMARK.md) and
its scoreboards are in [docs/benchmark/](../../docs/benchmark/).

History: in February 2026 this page compared OP25 and trunker on the 30 s CC
recording alone. On CQPSK, OP25 decoded 991 TSBKs and trunker 1223. On C4FM,
OP25 decoded 15 and trunker 857. Some of its opcode names have since been
corrected: 0x39 is SCCB and 0x20 is ACK_RSP_FNE. The files in this
directory are that study's raw outputs and its comparison script. The two
scripts that ran OP25 by importing its modules were removed: the benchmark
runs every competitor as a separate process instead.
