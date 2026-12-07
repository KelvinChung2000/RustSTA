---
title: RustSTA — Pure-Rust Multi-Corner Static Timing, SI & Power Engine
description: Clean-room pure-Rust multi-corner Static Timing Analysis (2x faster than OpenSTA, <=0.27 ps parity) with Exact CPPR, generated clocks, crosstalk/SI, CCS, VCD/SAIF power, and Arc<TimingLib> incremental ECOs.
---

# RustSTA

Clean-room, deterministic multi-corner **Static Timing Analysis (STA)**, **Exact CPPR**, **generated clocks**, **decoupled PVT × RC corners**, **crosstalk / signal integrity (SI)**, **CCS high-resistance driver modeling**, and **VCD/SAIF power analysis** in pure Rust — with sub-picosecond OpenSTA parity (`≤ 0.27–0.30 ps`), zero-clone `Arc<TimingLib>` incremental ECOs, and shared memory-mapped workspaces.

[All RustEDA modules](https://lab-emi.github.io/RustEDA/) · [Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/) · [Phase 10 Campaign](https://lab-emi.github.io/RustEDA/benchmarks/phase10-pure-rust-campaign/) · [Development status](development-status.md)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/ruststa-banner.svg">
  <img src="assets/ruststa-banner.gif" alt="RustSTA pipeline: gate netlist, Liberty, SDC and SPEF inputs feeding a timing graph to report bounded critical paths" width="1200">
</picture>

## Highlights

| Benchmark / Gate (receipt-backed) | RustSTA | OpenSTA 3.1 / 3.2 | Delta |
| --- | ---: | ---: | --- |
| **TT + SS timing wall time** (Ibex, 4T / 2T) | **2.82 s / 3.91 s** | `5.47 s / 6.08 s` | **1.94–2.0× faster** |
| **Multi-design 3-corner signoff** (IHP & SKY130, M6 12T) | **1.17–3.04 s** (SS+TT+FF) | `2.47–6.15 s` (2 corners) | **1.58×–2.35× faster** (`≤ 0.02%` Fmax Δ, `0/0/0` DRVs) |
| **Worst peak RSS** (4T / 2T) | **150.5 MiB / 121.2 MiB** | `172.2 MiB / 172.0 MiB` | **−12.6% / −29.5% RAM** |
| **Same-SPEF OpenSTA parity** (Ibex TT + SS / Phase 10 20 corners) | **≤ 0.270 ps / ≤ 0.298 ps** | Reference | **Pass (< 1 ps gate)** |
| **Signoff features** (CPPR, gen-clocks, PVT×RC, SI, CCS, VCD/SAIF power) | **Native pure Rust** | OpenSTA 3.2.0 | **Phase 2 gates PASSED** |
| **Incremental ECO (`Arc<TimingLib>`)** | **3.04×–3.15× faster** | Cold reload | **Powers `rustroad resize`** |
| **Metal DF64 / F32 kernel** (`722k` nodes / `1M` arcs) | **10.2 ms / 10.1 ms** | `57.6` (1T) / `12.1 ms` (12T) | **5.65× vs 1T · `--device auto` safe fallback** |

## Guides & Reference

- **Get started**: [Installation](guide/installation.md) · [Quickstart](guide/quickstart.md) · [Timing](guide/timing.md) · [SPEF](guide/spef.md) · [AI Agents](guide/agents.md)
- **Verification**: [OpenSTA checks](guide/checking.md) · [RC waveforms](verification/rc-waveforms.md) · [Dual-PDK suite](verification/pdk.md) · [Requirements](verification/requirements.md)
- **Reference**: [CLI](reference/cli.md) · [Reports](reference/reports.md) · [Scope](reference/scope.md) · [Architecture](architecture/index.md)

## Known Limits

- ECSM current-source tables and unsupported exotic SDC commands emit explicit coded diagnostics rather than silent approximations.
- Historical campaigns and memory/RSS follow-ups are preserved in [Development status](development-status.md) and [RustEDA Benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/).
