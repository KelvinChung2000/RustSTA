<p align="center">
  <img src="docs/assets/ruststa-wordmark.svg" alt="RustSTA — Multi-corner static timing" width="360">
</p>

<p align="center">
  <strong>Clean-room, deterministic pure-Rust static timing analysis (STA), Exact CPPR, crosstalk/SI, CCS driver modeling, and VCD/SAIF power analysis.</strong><br>
  2.0× faster than OpenSTA · ≤ 0.27 ps parity · 12.6%–29.5% less RAM · Zero-clone <code>Arc&lt;TimingLib&gt;</code> incremental ECO engine · Three open PDKs<br><br>
  <a href="https://lab-emi.github.io/RustEDA/modules/ruststa/">Documentation</a> ·
  <a href="https://github.com/lab-emi/RustEDA">RustEDA Suite</a> ·
  <a href="https://lab-emi.github.io/RustEDA/benchmarks/">Benchmarks</a> ·
  <a href="docs/development-status.md">Development Status</a> ·
  <a href="LICENSE">Apache-2.0</a>
</p>

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="docs/assets/ruststa-banner.svg">
  <img src="docs/assets/ruststa-banner.gif" alt="RustSTA pipeline: gate netlist, Liberty, SDC and SPEF inputs feeding a timing graph to report bounded critical paths" width="1200">
</picture>

## Why RustSTA?

In traditional RTL-to-GDS flows like LibreLane, **OpenSTA** is launched up to **6× per run** via process restarts and full file reloads — consuming minutes of turnaround time across pre-PnR, mid-PnR, CTS, resizer, and signoff stages. **RustSTA** is a clean-room, **100% pure-Rust** replacement for OpenSTA delivering **sub-picosecond parity** at **2× the standalone speed**, **5.2× in-flow speedup**, and **3.04×–3.15× faster incremental resizer loops**:

- **Sub-Picosecond OpenSTA Parity (`≤ 0.27–0.30 ps`)**: Matches OpenSTA 3.1.0/3.2.0 within **0.270 ps** on Ibex SG13G2 (8 TT/SS worst slacks), **0.036 / 0.049 ps** across 332 SKY130/GF180 values, and **≤ 0.2978 ps** across all **20 / 20** live Phase 10 clocked corners across all three open PDKs.
- **Full Signoff Timing & Signal Integrity**: Supports multi-corner NLDM + **CCS high-resistance driver modeling**, **Exact Common Path Pessimism Removal (CPPR)**, **generated clocks** (`create_generated_clock`), **decoupled PVT × RC scenario matrices**, and **Crosstalk / Signal Integrity (SI)** — all verified `< 1 ps` against OpenSTA 3.2.0.
- **Pure-Rust VCD/SAIF Power Engine (`ruststa power`)**: Streams VCD (directly from `RustSim`) and SAIF switching activity into internal/switching/leakage power reports and binary `power.rbin` tables consumed directly by `RustROAD ir-drop` and `rustroad pdn`.
- **Zero-Clone Incremental `Arc<TimingLib>` Engine**: Shares parsed Liberty tables across incremental ECO sessions, powering `RustROAD`'s in-memory `rustroad-resizer` at **3.04×–3.15× speedup** with bit-identical results across `1 / 2 / 4 / 8` threads.

---

## Verified Benchmarks & Oracle Parity

All measurements come from receipt-backed comparisons on identical netlists, Liberty, SDC, and SPEF ([Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) · [Phase 10 Campaign](https://lab-emi.github.io/RustEDA/benchmarks/phase10-pure-rust-campaign/)):

| Benchmark / Verification Gate | RustSTA | Reference (`OpenSTA 3.1 / 3.2`) | RustSTA Delta |
| --- | ---: | ---: | --- |
| **TT + SS timing wall time** (Ibex, 4T / 2T) | **2.82 s / 3.91 s** | `5.47 s / 6.08 s` | **1.94–2.0× faster** (`1.6×` at 2T) |
| **Worst peak RSS** (4T / 2T) | **150.5 MiB / 121.2 MiB** | `172.2 MiB / 172.0 MiB` | **−12.6% / −29.5% less RAM** |
| **In-flow static timing stage** (Ibex SG13G2) | **26.96 s** | `138.93 s` (LibreLane 6×) | **5.2× faster** |
| **Same-SPEF Ibex parity** (8 TT/SS worst slacks) | **≤ 0.270 ps max Δ** | OpenSTA 3.1.0 | **Pass (< 1 ps gate)** |
| **Phase 10 3-PDK live parity** (20/20 corners, incl. SRAM) | **≤ 0.2978 ps max Δ** | OpenSTA 3.2.0 | **20 / 20 PASS (< 1 ps)** |
| **CPPR, Generated Clocks, SI/Crosstalk, CCS, Power** | **All verified** | OpenSTA 3.2.0 | **Phase 2 gates PASSED** |
| **Zero-clone `Arc<TimingLib>` incremental ECO** | **3.04×–3.15×** | Cold session reload | **Powers `rustroad resize`** |

---

## Core Capabilities

- **NLDM + CCS + SPEF RC Waveforms**: 1D–3D Liberty lookup tables, CCS high-R driver receiver models, SRAM macro timing, early/late OCV derates, Exact CPPR, generated clocks, decoupled PVT × RC scenarios, crosstalk/SI delta-delay, Elmore/effective-capacitance (`f64`) charge fitting, and propagated clocks.
- **Deterministic Parallel Timing Graph**: Contiguous SoA/CSR buffers (`rusteda-compute`) with level-parallel Rayon execution, `O(V + E)` topological DP, heap-bounded top-K path extraction (`--max-paths`, `--max-expansions`), and SCC cycle detection.
- **Streaming Power & SDF Export**: `ruststa power` (vectorless, streaming VCD, SAIF → JSON + `power.rbin`) and IEEE 1497 SDF export for `RustSim` gate-level timing verification.
- **Agent-Ready Workspace CLI**: Shared mmap workspace (`--workspace`, `--base-rev`), shell-safe handles (`path1`, `rev3`), explicit scope fields (`corner`, `wire_model`, `unconstrained_endpoints`), and `rusteda.v1` JSON.

## Quick Start

```sh
# Build the CLIs (or via superproject: ./dev build RustSTA --release)
cargo build --locked --release -p rusteda-cli -p ruststa-cli

# Import design, run multi-corner STA, inspect worst path, and compute VCD power
WS=.work/timing_ws
rusteda init --workspace "$WS" --format json
rusteda import --workspace "$WS" --base-rev rev0 \
  --lib cells_tt.lib --corner tt --spef routed.spef --spef-corner tt \
  --netlist routed.v --sdc design.sdc --format json
ruststa run --workspace "$WS" --base-rev rev1 \
  --threads 4 --max-paths 10 --max-state-gib 2 --format json
ruststa report --workspace "$WS" --rev rev2 --section summary --format json
ruststa power --workspace "$WS" --rev rev2 --lib cells_tt.lib \
  --vcd activity.vcd --vcd-scope tb/dut --out-rbin power.rbin --format json
```

See [Quickstart](docs/guide/quickstart.md), [CLI Reference](docs/reference/cli.md), and [SPEF & RC Waveforms](docs/guide/spef.md).

## Honest Scope & Known Limits

- **Explicit diagnostics on edge cases**: ECSM current models and exotic SDC exceptions outside the supported subset emit explicit coded diagnostics rather than silent approximations.
- **CPU baseline vs GPU experiments**: Deterministic Rayon CPU execution is the qualified baseline; optional CUDA/Ngspice cross-check paths remain separate experimental tracks.
- **Historical records**: Archived host campaigns and allocator RSS root-cause analyses are documented in [Development Status](docs/development-status.md) and [RustEDA Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/).

## License

Apache-2.0 — see [LICENSE](LICENSE).
