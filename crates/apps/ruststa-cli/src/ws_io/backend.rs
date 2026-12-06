// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Backend and `--device` parsing helpers for workspace timing commands.

use rusteda_compute::device::DeviceChoice;
use rusteda_workspace::Error;
use ruststa::engine::prop::lower::BackendKind;

/// Resolved backend, optional `--device` policy, and fallback canonical scope string.
pub fn parse_backend_choice(
    raw: &str,
) -> Result<(BackendKind, Option<DeviceChoice>, &'static str), Error> {
    match raw {
        "cpu" => Ok((BackendKind::Cpu, None, "cpu")),
        "auto" => Ok((BackendKind::Cpu, Some(DeviceChoice::Auto), "auto")),
        "metal" | "mps" => {
            #[cfg(all(feature = "metal", target_os = "macos"))]
            {
                Ok((BackendKind::Metal, None, "metal"))
            }
            #[cfg(not(all(feature = "metal", target_os = "macos")))]
            {
                Err(Error::BackendUnavailable(
                    "metal: Metal GPU backend is only available on macOS with the 'metal' feature"
                        .to_string(),
                ))
            }
        }
        "cuda" | "cuda-native" => {
            #[cfg(feature = "cuda")]
            {
                Ok((BackendKind::Cuda, None, "cuda"))
            }
            #[cfg(not(feature = "cuda"))]
            {
                Err(Error::BackendUnavailable(
                    "cuda: this build of ruststa was compiled without the 'cuda' feature"
                        .to_string(),
                ))
            }
        }
        "gpu" => {
            #[cfg(feature = "cuda")]
            {
                Ok((BackendKind::Gpu, None, "cuda"))
            }
            #[cfg(all(not(feature = "cuda"), feature = "metal", target_os = "macos"))]
            {
                Ok((BackendKind::Gpu, None, "metal"))
            }
            #[cfg(all(
                not(feature = "cuda"),
                not(all(feature = "metal", target_os = "macos"))
            ))]
            {
                Err(Error::BackendUnavailable(
                    "gpu: no GPU backend is compiled into this build of ruststa".to_string(),
                ))
            }
        }
        "wgpu" => Err(Error::BackendUnavailable(
            "wgpu: backend 'wgpu' is not supported by ruststa".to_string(),
        )),
        other => Err(Error::usage(format!(
            "invalid value '{other}' for '--backend <BACKEND>': expected cpu, gpu, auto, metal, or cuda"
        ))),
    }
}

/// Resolved backend and its canonical scope string (`"cpu"`, `"metal"`, `"cuda"`, or `"auto"`).
pub fn parse_backend(raw: &str) -> Result<(BackendKind, &'static str), Error> {
    parse_backend_choice(raw).map(|(kind, _, name)| (kind, name))
}
