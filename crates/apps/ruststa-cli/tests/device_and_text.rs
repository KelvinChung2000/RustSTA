// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Tests for `--device`, Metal GPU execution, `--version` backends, and human-readable text output.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rusteda_core::liberty::{Direction, Library};
use rusteda_core::netlist::{FrozenNetlist, PinDir};
use rusteda_formats::liberty::read_text;
use rusteda_formats::sdc::{self, Env as SdcEnv, Limits as SdcLimits, Source as SdcSource};
use rusteda_formats::verilog::netlist::read_structural;
use rusteda_workspace::{
    ErrorCode, Hash64, Invocation, JsonMap, RbinWriter, Upstream, Workspace, exit, rlib,
};
use ruststa_fixtures::liberty::{Variant, library};
use ruststa_fixtures::netlists::corpus;
use serde_json::Value;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ruststa"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "ruststa-dev-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("create temp dir");
    base
}

fn run_cmd(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env_remove("NO_COLOR")
        .env_remove("RUSTEDA_DEVICE")
        .stdin(Stdio::null())
        .output()
        .expect("spawn ruststa")
}

fn parse_verilog_to_frozen(
    name: &str,
    verilog_text: &str,
    lib: &Library,
) -> FrozenNetlist<'static> {
    read_structural(verilog_text, name, &|cell_name| {
        let cell = lib.cells.iter().find(|c| c.name == cell_name)?;
        Some(
            cell.pins
                .iter()
                .map(|p| {
                    let dir = match p.direction {
                        Direction::Input => PinDir::Input,
                        Direction::Output => PinDir::Output,
                        Direction::Inout => PinDir::Inout,
                        Direction::Internal => PinDir::Other,
                    };
                    (p.name.clone(), dir)
                })
                .collect(),
        )
    })
    .expect("read_structural")
    .freeze()
}

fn setup_counter_ws(ws_path: &Path) {
    let inv_init = Invocation::new(
        "rusteda",
        "0.2.0",
        "rusteda init",
        vec!["rusteda".to_string()],
    );
    let ws = Workspace::init(ws_path, &inv_init).expect("init").workspace;
    let lib_text = library(Variant::Full);
    let lib = read_text(&lib_text, "wt_full.lib").expect("lib");
    let cached = rlib::put(&ws, &lib, lib_text.as_bytes()).expect("rlib");
    let d = corpus("counter").expect("counter");
    let frozen = parse_verilog_to_frozen("counter.v", d.text, &lib);
    let sdc_text = "create_clock -name clk -period 2.0 [get_ports clk_i]\n\
                    set_input_delay -clock clk 0.1 [get_ports rst_ni]\n\
                    set_input_delay -clock clk 0.1 [get_ports en_i]\n\
                    set_input_delay -clock clk 0.1 [get_ports clr_i]\n\
                    set_output_delay -clock clk 0.1 [all_outputs]\n";
    let (sdc_model, _) = sdc::read(
        &[SdcSource::with_hash(
            "counter.sdc",
            sdc_text,
            Hash64::of(sdc_text.as_bytes()).0,
        )],
        &SdcEnv::default(),
        &SdcLimits::default(),
    );
    let inv_imp = Invocation::new(
        "rusteda",
        "0.2.0",
        "rusteda import",
        vec!["rusteda".to_string()],
    );
    let base = ws.resolve_base("rev0").expect("rev0");
    let mut txn = ws.begin(base, &inv_imp).expect("begin");
    txn.add_library(cached.entry("default", "wt_full.lib"))
        .expect("add lib");
    rusteda_workspace::netlist::add_to_txn(&mut txn, &frozen, Upstream::new()).expect("netlist");
    let sections = sdc_model.to_sections();
    let mut writer = RbinWriter::new("CONSTR", 1).expect("CONSTR writer");
    for sec in &sections {
        writer
            .section_bytes(u32::from(sec.id), sec.elem_size, sec.bytes.as_slice())
            .expect("section_bytes");
    }
    txn.add_rbin("constraints", "constraints.rbin", &writer, Upstream::new())
        .expect("constraints");
    txn.commit(JsonMap::new()).expect("commit");
}

#[test]
fn version_help_device_conflict_and_text_output() {
    let dir = temp_dir("text-and-device");
    let ws = dir.join("ws");
    setup_counter_ws(&ws);
    let ws_s = ws.to_str().unwrap();

    // 1. `--version` lists `metal` on macOS when compiled with `metal`.
    let ver = run_cmd(&["--version"]);
    assert_eq!(ver.status.code(), Some(0));
    let ver_s = String::from_utf8(ver.stdout).unwrap();
    assert!(ver_s.contains("cpu"), "{ver_s}");
    if cfg!(all(feature = "metal", target_os = "macos")) {
        assert!(ver_s.contains("metal"), "{ver_s}");
    }

    // 2. `--help` includes Getting started examples.
    let help = run_cmd(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let help_s = String::from_utf8(help.stdout).unwrap();
    assert!(help_s.contains("Getting started:"), "{help_s}");
    assert!(help_s.contains("--device"), "{help_s}");

    // 3. Conflicting explicit `--device` and `--backend` return Usage error.
    let conflict = run_cmd(&[
        "--format",
        "json",
        "--device",
        "auto",
        "run",
        "-w",
        ws_s,
        "--base-rev",
        "rev1",
        "--backend",
        "cpu",
    ]);
    assert_eq!(conflict.status.code(), Some(exit::REJECTED));
    let env: Value = serde_json::from_slice(&conflict.stdout).unwrap();
    assert_eq!(env["ok"], false);
    assert_eq!(env["error"]["code"], ErrorCode::Usage.as_str());

    // 4. Text-mode `ruststa run` renders a clean human-readable summary (no raw JSON blob).
    let run_text = run_cmd(&["--device", "auto", "run", "-w", ws_s, "--base-rev", "rev1"]);
    assert_eq!(
        run_text.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&run_text.stderr)
    );
    let out = String::from_utf8(run_text.stdout).unwrap();
    assert!(out.contains("corners:"), "{out}");
    assert!(out.contains("setup:"), "{out}");
    assert!(out.contains("WNS="), "{out}");
    assert!(out.contains("TNS="), "{out}");
    assert!(out.contains("drv:"), "{out}");
    assert!(out.contains("backend="), "{out}");
    assert!(
        !out.contains("{\"") && !out.contains("scope: {"),
        "text output should not dump raw JSON blobs:\n{out}"
    );

    // 5. Metal GPU execution on macOS matches CPU timing and reports `scope.backend == "metal"`.
    if cfg!(all(feature = "metal", target_os = "macos")) {
        let cpu_out = run_cmd(&[
            "--format",
            "json",
            "--device",
            "cpu",
            "run",
            "-w",
            ws_s,
            "--base-rev",
            "rev2",
        ]);
        assert_eq!(
            cpu_out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&cpu_out.stderr)
        );
        let cpu_env: Value = serde_json::from_slice(&cpu_out.stdout).unwrap();
        assert_eq!(cpu_env["scope"]["backend"], "cpu");

        let metal_out = run_cmd(&[
            "--format",
            "json",
            "--device",
            "metal",
            "run",
            "-w",
            ws_s,
            "--base-rev",
            "rev3",
        ]);
        assert_eq!(
            metal_out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&metal_out.stderr)
        );
        let metal_env: Value = serde_json::from_slice(&metal_out.stdout).unwrap();
        assert_eq!(metal_env["scope"]["backend"], "metal");
        let cpu_wns = cpu_env["metrics"]["worst_setup_slack_ns"].as_f64().unwrap();
        let metal_wns = metal_env["metrics"]["worst_setup_slack_ns"]
            .as_f64()
            .unwrap();
        assert!(
            (cpu_wns - metal_wns).abs() < 1e-11,
            "cpu={cpu_wns} vs metal={metal_wns}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
