---
title: RustSTA — Pure-Rust Multi-Corner Static Timing, SI & Power Engine
description: Clean-room pure-Rust multi-corner Static Timing Analysis (1.70x-2.30x faster 3-corner signoff vs OpenSTA 3.2.0 on Apple M6, 0% GPU E2E, <=0.30 ps parity) with Exact CPPR, generated clocks, crosstalk/SI, CCS, VCD/SAIF power, and Arc<TimingLib> incremental ECOs.
---

# RustSTA

Clean-room, deterministic multi-corner **Static Timing Analysis (STA)**, **Exact CPPR**, **generated clocks**, **decoupled PVT × RC corners**, **crosstalk / signal integrity (SI)**, **CCS high-resistance driver modeling**, and **VCD/SAIF power analysis** in pure Rust — delivering **`1.70×–2.30×` faster same-host Apple M6 3-corner signoff (`0% GPU`)** with sub-picosecond OpenSTA 3.2.0 parity (`≤ 0.30 ps` / `≤ 0.02%` Fmax), zero-clone `Arc<TimingLib>` incremental ECOs, and shared memory-mapped workspaces.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Apple M6 Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/) · [Phase 10 Campaign](https://lab-emi.github.io/RustEDA/benchmarks/phase10-pure-rust-campaign/) · [Development status](development-status.md)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/ruststa-banner.svg">
  <img src="assets/ruststa-banner.gif" alt="RustSTA pipeline: gate netlist, Liberty, SDC and SPEF inputs feeding a timing graph to report bounded critical paths" width="1200">
</picture>

## Same-Host Apple M6 Highlights (`12T` · CPU vs. Metal GPU Labeled)

| Benchmark / Gate (Same Apple M6 Host) | RustSTA | OpenSTA 3.2.0 | Delta | Compute / GPU |
| --- | ---: | ---: | --- | :---: |
| **Multi-design 3-corner signoff** (`sky130` / `aes` / `picorv32` / `sha256`, 12T) | **1.22 / 3.30 / 2.77 / 1.54 s** (SS+TT+FF) | `2.81 / 6.10 / 5.08 / 2.63 s` (`3× OpenSTA`) | **1.70×–2.30× faster**, `≤ 0.02%` Fmax Δ | **CPU (0% GPU)** |
| **Phase 10 3-PDK live parity** (`20/20` corners, incl. SRAM) | **≤ 0.2978 ps max Δ** | Reference | **20 / 20 PASS (< 1 ps gate)** | **CPU (0% GPU)** |
| **Signoff features** (CPPR, gen-clocks, PVT×RC, SI, CCS, VCD/SAIF power) | **Native pure Rust** | OpenSTA 3.2.0 | **Phase 2 gates PASSED** | **CPU (0% GPU)** |
| **Incremental ECO (`Arc<TimingLib>`)** | **3.04×–3.15× faster** | Cold reload | **Powers `rustroad resize`** | **CPU (0% GPU)** |
| **Metal DF64 / F32 resident kernel** (`722k` nodes / `1M` arcs) | **10.2 ms / 10.1 ms** | `57.6` (1T) / `12.1 ms` (12T) CPU | **5.65× vs 1T · 1.19× vs 12T kernel** | **Apple M6 Metal GPU** |

## Guides & Reference

- **Get started**: [Installation](guide/installation.md) · [Quickstart](guide/quickstart.md) · [Timing](guide/timing.md) · [SPEF](guide/spef.md) · [AI Agents](guide/agents.md)
- **Verification**: [OpenSTA checks](guide/checking.md) · [RC waveforms](verification/rc-waveforms.md) · [Dual-PDK suite](verification/pdk.md) · [Requirements](verification/requirements.md)
- **Reference**: [CLI](reference/cli.md) · [Reports](reference/reports.md) · [Scope](reference/scope.md) · [Architecture](architecture/index.md)

## Known Limits

- ECSM current-source tables and unsupported exotic SDC commands emit explicit coded diagnostics rather than silent approximations.
- Single-pass and E2E signoff runs stay on multi-core CPU (`0% GPU`) under `--device auto`; Metal/CUDA propagation applies to large resident sessions.
