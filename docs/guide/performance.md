<!-- SPDX-License-Identifier: Apache-2.0 -->
<!-- SPDX-FileCopyrightText: 2026 RustSTA contributors -->

# Performance and memory

RustSTA separates timing propagation from mapped result queries. Measure the
workflow you actually need: input import, graph lowering, analysis, persistence,
and any host/device synchronization all contribute to elapsed time.

All published RustSTA benchmark numbers are measured **strictly on Apple M6**
(`12` logical cores, `32 GiB` UMA, `macOS 27.2.1 arm64`, pinned LLVM `rustc 1.100.0`)
against native Apple Silicon `arm64` **OpenSTA 3.2.0** (`12` threads). Earlier
4-vCPU Linux Xeon snapshots have been retired so all published metrics come from
a single fair same-host comparison.

**GPU disclosure**: All single-pass signoff STA, 3-corner E2E flow runs, power,
and incremental resizer loops execute **100% on CPU (`0% GPU`)** under `--device auto`.
Avoid treating the resident Metal GPU propagation kernel (`722k` nodes / `1M` arcs,
`1.19×` vs 12T CPU) as end-to-end single-pass STA wall time.

## Same-Host Apple M6 Multi-Corner Signoff (12T, 0% GPU)

Head-to-head 3-corner (`SS` + `TT` + `FF`) post-route signoff STA from the
[Apple M6 Same-Host Multi-Design Benchmark](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/):

| Design (PDK) | Compute / GPU | RustSTA 3-Corner Wall | Native `OpenSTA 3.2.0` 3-Corner Wall | Speedup |
| --- | --- | ---: | ---: | ---: |
| **`sky130_sha256_core`** (`sky130A`) | **CPU (0% GPU)** | **1.22 s** | `2.81 s` | **2.30×** |
| **`ihp_aes_core`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **3.30 s** | `6.10 s` | **1.85×** |
| **`ihp_picorv32_top`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **2.77 s** | `5.08 s` | **1.84×** |
| **`ihp_sha256_core`** (`ihp-sg13g2`) | **CPU (0% GPU)** | **1.54 s** | `2.63 s` | **1.70×** |

Additional Apple M6 measurements:

- **Incremental resizer (`Arc<TimingLib>` zero-clone session, `CPU, 0% GPU`)**: **3.04×–3.15×** faster in-process incremental resizing vs full re-timing.
- **Large resident Metal GPU propagation kernel (`722k` nodes / `1M` arcs, Apple M6 Metal GPU)**: **`10.2 ms`** DF64 (`10.1 ms` F32) vs **`12.1 ms`** 12T CPU (**`1.19×` vs 12T / `5.65×` vs 1T**, bit-exact `0.000 ps` parity; requires resident GPU graph, not used in single-pass E2E flows).
- **Accuracy vs OpenSTA**: **`≤ 0.27 ps`** max setup/hold slack delta on identical SPEF (zero violations of the 1 ps parity gate), plus native `ruststa power --vcd` (`≤ 2.4%` vs OpenSTA `report_power`) and IEEE 1497 SDF export.

[Apple M6 Multi-Design Receipt](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/) ·
[Development status](../development-status.md) ·
[All benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/)

## Measure an analysis

```bash
RUSTSTA_PHASES=1 /usr/bin/time -l \
  ruststa run --workspace ./ws --base-rev rev1 \
    --threads 0 --device auto --max-paths 10 --max-state-gib 4 --format json \
    > timing.json 2> timing.stderr
```

Use a fresh, equivalently prepared workspace for each mutating repetition.
Record cold/warm cache policy, host CPU, worker allocation, input hashes, backend,
precision, corner, wire model and unconstrained endpoint count. Report WNS/TNS,
path/check agreement and peak RSS beside wall time. If import is outside the
timer, label the number analysis-only.

The `RUSTSTA_PHASES=1` diagnostics help locate import, graph and propagation
costs. On Linux glibc hosts, `ruststa` fixes the allocator's mmap threshold at
1 MiB unless `MALLOC_MMAP_THRESHOLD_` or `GLIBC_TUNABLES` already sets it, and
returns free pages at the end of every analysis phase.

## Bound the workload

Estimate state as objects × bytes per entry × corners × workers, accounting for
per-node/arc vectors, timing tags and worker scratch. Ranked path counts do not
bound every other state table. Keep `--max-paths` and `--max-state-gib` explicit
when running unfamiliar inputs.

Use topological propagation and bounded extraction rather than enumerating all
paths through reconvergent logic. Restrict report output with `--limit`.

## Existing harnesses

The CLI package includes `run_e2e` and `backends` benchmark targets, and the
[PDK suite](../verification/pdk.md) includes large store/query cases. Run them
only after an input-specific memory estimate and host preflight. Compare GPU
results to CPU reference results and external timing to pinned OpenSTA outputs.
