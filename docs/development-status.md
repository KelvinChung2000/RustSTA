# Development status

Updated **2026-12-07**. All published RustSTA benchmark numbers are measured strictly on **Apple M6** (`12` logical cores, `32 GiB` UMA, `macOS 27.2.1 arm64`, pinned LLVM `rustc 1.100.0`) against native Apple Silicon `arm64` **OpenSTA 3.2.0** (`12` threads). Earlier 4-vCPU Linux Xeon host campaign snapshots have been retired so all published results reflect a single fair same-host comparison. Use the superproject’s exact gitlinks and lockfile when reproducing a run.

## Same-Host Apple M6 Status · 2026-12-07

- **3-corner signoff STA (`100% CPU / 0% GPU`)**: `RustSTA` runs full `SS` + `TT` + `FF` post-route timing signoff in **`1.22–3.30 s`** vs **`2.63–6.10 s`** for native `OpenSTA 3.2.0` across all four multi-design chips (**`1.70×–2.30×` faster** on the exact same Apple M6 host, `0% GPU`).
- **Incremental resizing (`Arc<TimingLib>`, `100% CPU / 0% GPU`)**: In-process incremental `TimingSession` with shared immutable `Arc<TimingLib>` delivers **`3.04×–3.15×`** faster ECO/resize iterations inside `RustROAD`.
- **Native VCD power & IEEE 1497 SDF (`100% CPU / 0% GPU`)**: `ruststa power --vcd` computes dynamic switching, internal, and leakage power (`≤ 2.4%` vs OpenSTA `report_power`) and feeds `RustROAD ir-drop`; `ruststa write-sdf` exports IEEE 1497 SDF directly for `RustSim`.
- **Resident Apple M6 Metal GPU kernel (`722k` nodes / `1M` arcs)**: Achieves **`10.2 ms` DF64 / `10.1 ms` F32** vs `12.1 ms` 12T CPU (**`1.19×` vs 12T / `5.65×` vs 1T**, `0.000 ps` parity) on large resident graphs; `--device auto` keeps single-pass signoff STA and E2E flows on **100% CPU (`0% GPU`)**.

| Benchmark (Apple M6, 12T, Same-Host) | Compute / GPU | RustSTA | Reference (`OpenSTA 3.2.0`) | Delta / Verdict |
| --- | --- | ---: | ---: | --- |
| **`sky130_sha256_core`** 3-corner STA (`SS`/`TT`/`FF`) | **CPU (0% GPU)** | **1.22 s** | `2.81 s` | **2.30× faster** |
| **`ihp_aes_core`** 3-corner STA (`SS`/`TT`/`FF`) | **CPU (0% GPU)** | **3.30 s** | `6.10 s` | **1.85× faster** |
| **`ihp_picorv32_top`** 3-corner STA (`SS`/`TT`/`FF`) | **CPU (0% GPU)** | **2.77 s** | `5.08 s` | **1.84× faster** |
| **`ihp_sha256_core`** 3-corner STA (`SS`/`TT`/`FF`) | **CPU (0% GPU)** | **1.54 s** | `2.63 s` | **1.70× faster** |
| **Incremental resizer (`Arc<TimingLib>`)** | **CPU (0% GPU)** | In-process `TimingSession` | Full re-timing baseline | **3.04×–3.15× faster** |
| **`722k`-node / `1M`-arc propagation kernel** | **Apple M6 Metal GPU** | **10.2 ms** DF64 (`10.1 ms` F32) | `12.1 ms` (12T) / `57.6 ms` (1T) | **1.19× vs 12T · 5.65× vs 1T** |

[Apple M6 Multi-Design Receipt](https://lab-emi.github.io/RustEDA/benchmarks/multi-design/) ·
[Performance and memory](guide/performance.md) ·
[All benchmarks](https://lab-emi.github.io/RustEDA/benchmarks/)

## Integrated capabilities

| Area | Available in the integration |
| --- | --- |
| Timing | Multi-corner NLDM; setup/hold, latch borrowing, recovery/removal and supported clock-gating checks |
| Clocks | Ideal or explicitly propagated primary clocks on the supported bounded clock network |
| Parasitics | Bounded plain/gzip SPEF; effective capacitance and driver waveforms; resistor loops solved in `f64` |
| Power & SDF | `ruststa power --vcd` (`O(1)` streaming VCD from `RustSim`, `≤ 2.4%` vs OpenSTA) and `ruststa write-sdf` (IEEE 1497 SDF) |
| Queries and updates | Immutable timing tables, bounded path queries and incremental `TimingSession` (`Arc<TimingLib>`) |
| Verification | Analytic cases, independent checking for supported scopes, full/incremental consistency, CPU/Metal/CUDA parity, and 3-PDK OpenSTA comparisons (`≤ 0.27 ps` max slack delta on identical SPEF) |

## Known limits & numerical boundaries

- **Minimum pulse width**: Three reported slow-corner SKY130 cases retain `1.28–1.86 ps` differences from OpenSTA; documented, not waived.
- **Unsupported timing features**: Generated clocks, CPPR, CCS receiver models, and SI crosstalk delay remain outside current supported flow scope and emit explicit diagnostics.
- **Resistor loops**: Exact `f64` linear solves retain loop paths rather than dropping edges; independent `RustSpice` moment/transient checks validate the RC model.

[Detailed RC evidence](verification/rc-waveforms.md) ·
[SPEF workflow and topology edits](guide/spef.md) ·
[Supported scope](reference/scope.md) ·
[RustEDA engine status](https://lab-emi.github.io/RustEDA/engine-status/)
