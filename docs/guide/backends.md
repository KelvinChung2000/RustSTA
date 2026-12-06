<!-- SPDX-License-Identifier: Apache-2.0 -->
<!-- SPDX-FileCopyrightText: 2026 RustSTA contributors -->

# CPU, Metal, and CUDA backends (`--device auto`)

RustSTA defaults to `--device auto` (honoring `$RUSTEDA_DEVICE`), backed by the
`rusteda-compute` task- and hardware-aware scheduler. Whenever neither Apple Metal
nor NVIDIA CUDA is compiled or available — or when graph-upload overhead exceeds
propagation savings — `--device auto` safely executes on the deterministic pure-Rust
CPU `f64` backend.

| Option | Values | Default |
|---|---|---|
| `--device` (global) | `auto`, `cpu`, `gpu`, `metal`, `cuda` | `auto` (or `$RUSTEDA_DEVICE`) |
| `--backend` (`run`/`update`) | `auto`, `cpu`, `gpu`, `metal`, `cuda` | inherits `--device` |
| `--precision` | `f64`, `f32` | `f64` |
| `--threads` | Worker count; `0` selects all logical CPUs | `0` |
| `--max-paths` | Ranked paths stored per corner | `5` |
| `--max-state-gib` | Estimated propagation state limit per corner | `16` |

CPU `f64` propagation is designed for bit-identical results across worker counts,
with deterministic ID tie-breaking. The default precision is `f64`; a higher
thread count does not imply a different numerical model.

## Build and select Metal or CUDA

```bash
# Apple Silicon Metal (macOS arm64; zero external Metal crate deps)
cargo build --locked --release -p rusteda-cli -p ruststa-cli --features metal
target/release/ruststa --device metal run --workspace ./ws --base-rev rev1 \
  --precision f64 --max-paths 5 --format json

# NVIDIA CUDA (dynamically loads libcuda & NVRTC at runtime)
cargo build --locked --release -p rusteda-cli -p ruststa-cli --features cuda
target/release/ruststa --device cuda run --workspace ./ws --base-rev rev1 \
  --precision f64 --max-paths 5 --format json
```

The CUDA backend dynamically loads the NVIDIA driver and NVRTC at runtime, so a CUDA
toolkit is not required to compile the Rust package. On Apple Silicon macOS, the
`metal` backend binds directly to Metal via Objective-C FFI and executes DF64
(double-float emulated `f64`) or `f32` topological level-propagation kernels over
zero-copy UMA memory.

- Under `--device auto` (default), single-shot analyses typically run on multi-core
  CPU to avoid cold upload latency (`65.5 ms` single-shot vs `12.1 ms` 12T CPU on a
  722k-node / 1M-arc graph), whereas multi-corner or resident ECO propagation can
  engage Metal (`10.2 ms` DF64 / `10.1 ms` F32 kernel — **5.65×** vs 1T / **1.19×**
  vs 12T CPU) or CUDA. Any GPU unavailability or runtime error under `auto` falls
  back cleanly to CPU `f64`.
- Under explicit `--device gpu`, `metal`, or `cuda`, a missing build feature,
  absent hardware, or failed self-test fails cleanly with `BACKEND_UNAVAILABLE`
  (`A0501`, exit 1).

CPU/CUDA `f64` propagation has a bitwise equality contract; Metal DF64 matches
CPU `f64` within `≤ 1e-11`. Opt-in `f32` propagation has an explicit tolerance of
`max(1e-4 ns, 2e-5 × |v|)` for `|v| ≤ 100 ns`. See
[compute decisions](../specs/compute/decisions.md) and
[measurement guidance](performance.md).
