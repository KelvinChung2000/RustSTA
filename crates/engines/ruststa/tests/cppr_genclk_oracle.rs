// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Differential propagated-clock tests against OpenSTA 3.2 and original PDK Liberty data.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusteda_core::{
    job::Ctx,
    liberty::{Direction, Library},
    netlist::{GateNetlist, PinDir},
};
use rusteda_formats::{liberty::read_text, verilog::netlist::read_structural};
use ruststa::engine::{
    analysis::{AnalysisOptions, EngineAnalysis},
    input::constr::{CompiledConstraints, CornerLibs},
    prop::cppr::CpprMode,
};

struct Pdk {
    path: PathBuf,
    family: &'static str,
    buf: &'static str,
    inv: &'static str,
    or: &'static str,
    or_pins: [&'static str; 3],
    ff: &'static str,
    input: &'static str,
    buf_out: &'static str,
    inv_out: &'static str,
    reset: &'static str,
}

fn liberty_path(dir: &Path, file: &str, required: &str) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(dir).ok()?.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries.into_iter().rev() {
            let path = entry.path();
            if entry.file_name() == file
                && path.is_file()
                && path.to_string_lossy().contains(required)
            {
                return Some(path);
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            }
        }
    }
    None
}

fn pdks(root: &Path) -> Vec<Pdk> {
    vec![
        Pdk {
            path: liberty_path(
                &root.join("sky130"),
                "sky130_fd_sc_hd__tt_025C_1v80.lib",
                "/sky130A/",
            )
            .expect("SKY130A Liberty"),
            family: "SKY130A",
            buf: "sky130_fd_sc_hd__buf_1",
            inv: "sky130_fd_sc_hd__inv_1",
            or: "sky130_fd_sc_hd__or2_1",
            or_pins: ["A", "B", "X"],
            ff: "sky130_fd_sc_hd__dfxtp_1",
            input: "A",
            buf_out: "X",
            inv_out: "Y",
            reset: "",
        },
        Pdk {
            path: liberty_path(
                &root.join("ihp-open-pdk"),
                "sg13g2_stdcell_typ_1p20V_25C.lib",
                "/sg13g2_stdcell/",
            )
            .expect("SG13G2 Liberty"),
            family: "IHP SG13G2",
            buf: "sg13g2_buf_1",
            inv: "sg13g2_inv_1",
            or: "sg13g2_or2_1",
            or_pins: ["A", "B", "X"],
            ff: "sg13g2_dfrbpq_1",
            input: "A",
            buf_out: "X",
            inv_out: "Y",
            reset: ",.RESET_B(1'b1)",
        },
        Pdk {
            path: liberty_path(
                &root.join("gf180mcu"),
                "gf180mcu_fd_sc_mcu7t5v0__tt_025C_3v30.lib",
                "/gf180mcuD/",
            )
            .expect("GF180MCU D Liberty"),
            family: "GF180MCU D",
            buf: "gf180mcu_fd_sc_mcu7t5v0__buf_1",
            inv: "gf180mcu_fd_sc_mcu7t5v0__inv_1",
            or: "gf180mcu_fd_sc_mcu7t5v0__or2_1",
            or_pins: ["A1", "A2", "Z"],
            ff: "gf180mcu_fd_sc_mcu7t5v0__dffq_1",
            input: "I",
            buf_out: "Z",
            inv_out: "ZN",
            reset: "",
        },
    ]
}

fn netlist(text: &str, lib: &Library) -> GateNetlist {
    read_structural(text, "top.v", &|name| {
        let cell = lib.cells.iter().find(|c| c.name == name)?;
        Some(
            cell.pins
                .iter()
                .map(|pin| {
                    let direction = match pin.direction {
                        Direction::Input => PinDir::Input,
                        Direction::Output => PinDir::Output,
                        Direction::Inout => PinDir::Inout,
                        Direction::Internal => PinDir::Other,
                    };
                    (pin.name.clone(), direction)
                })
                .collect(),
        )
    })
    .unwrap()
}

struct Case {
    verilog: String,
    sdc: String,
    cppr: bool,
    mode: CpprMode,
}

fn case(pdk: &Pdk, i: usize) -> Case {
    use std::fmt::Write as _;
    let mut verilog = String::from("module top(input clk, input d, output q);\n");
    let gate = |name: &str, input: &str, output: &str, invert: bool| {
        let (cell, out_pin) = if invert {
            (pdk.inv, pdk.inv_out)
        } else {
            (pdk.buf, pdk.buf_out)
        };
        format!(
            "wire {output};\n{cell} {name}(.{in_pin}({input}), .{out_pin}({output}));\n",
            in_pin = pdk.input
        )
    };
    let ff = |name: &str, clk: &str, d: &str, q: &str| {
        format!(
            "{} {name}(.CLK({clk}), .D({d}), .Q({q}){});\n",
            pdk.ff, pdk.reset
        )
    };
    let mut trunk = String::from("clk");
    for j in 0..1 + i % 6 {
        let next = format!("t{j}");
        verilog.push_str(&gate(&format!("tbuf{j}"), &trunk, &next, false));
        trunk = next;
    }
    let variant = if i == 22 { 5 } else { i % 10 };
    let mut sdc =
        String::from("create_clock -name m -period 8 -waveform {0.4 4.2} [get_ports clk]\n");
    if matches!(i, 20 | 21) {
        verilog.push_str(&gate("fast", &trunk, "fast_ck", false));
        verilog.push_str(&gate("diverge", &trunk, "slow_ck0", false));
        verilog.push_str(&gate("slow", "slow_ck0", "slow_ck", false));
        let [a, b, y] = pdk.or_pins;
        writeln!(
            verilog,
            "wire joined; {} joiner(.{a}(fast_ck), .{b}(slow_ck), .{y}(joined));",
            pdk.or
        )
        .unwrap();
        verilog.push_str(&gate("a", "joined", "ck_a", false));
        verilog.push_str(&gate("b", "joined", "ck_b", i == 21));
    } else if variant < 3 {
        verilog.push_str(&gate("a", &trunk, "ck_a", variant == 1));
        verilog.push_str(&gate("b", &trunk, "ck_b", variant == 2));
    } else {
        verilog.push_str(&gate("a", &trunk, "ck_a", false));
        let flags = match variant {
            3 => "-divide_by 2",
            4 => "-divide_by 4",
            5 if i == 22 => "-multiply_by 3",
            5 => "-multiply_by 2",
            6 => "-edges {2 3 4} -edge_shift {0.10 0.15 0.10}",
            7 => "-combinational -invert",
            8 | 9 => "-combinational",
            _ => unreachable!(),
        };
        let target = if variant < 5 {
            verilog.push_str("wire root;\n");
            verilog.push_str(&ff("divider", &trunk, "d", "root"));
            "divider/Q".to_string()
        } else {
            let invert = matches!(variant, 6 | 7);
            verilog.push_str(&gate("generator", &trunk, "root", invert));
            format!(
                "generator/{}",
                if invert { pdk.inv_out } else { pdk.buf_out }
            )
        };
        writeln!(sdc, "create_generated_clock -name g -source [get_pins tbuf{}/{}] {flags} [get_pins {target}]", i % 6, pdk.buf_out).unwrap();
        if variant == 9 {
            verilog.push_str(&gate("g2", "root", "root2", false));
            writeln!(sdc, "create_generated_clock -name g2 -source [get_pins {target}] -master_clock [get_clocks g] -multiply_by 2 [get_pins g2/{}]", pdk.buf_out).unwrap();
        }
        verilog.push_str(&gate(
            "b",
            if variant == 9 { "root2" } else { "root" },
            "ck_b",
            false,
        ));
    }
    verilog.push_str("wire data;\n");
    let (a, b) = if i < 10 {
        ("ck_a", "ck_b")
    } else {
        ("ck_b", "ck_a")
    };
    verilog.push_str(&ff("launch", a, "d", "data"));
    verilog.push_str(&gate("data_buf", "data", "data_next", i.is_multiple_of(2)));
    verilog.push_str(&ff("capture", b, "data_next", "q"));
    verilog.push_str("endmodule\n");
    sdc.push_str("set_propagated_clock [all_clocks]\nset_input_transition 0.11 [get_ports clk]\nset_input_delay -clock m 0.23 [get_ports d]\nset_timing_derate -early 0.9\nset_timing_derate -late 1.1\n");
    Case {
        verilog,
        sdc,
        cppr: !matches!(i, 0 | 10),
        mode: if matches!(i, 1 | 12 | 17) {
            CpprMode::SamePin
        } else {
            CpprMode::SameTransition
        },
    }
}

#[test]
fn cppr_generated_clocks_match_opensta() {
    let sta = std::env::var_os("RUSTSTA_OPENSTA")
        .map_or_else(|| PathBuf::from("/Users/cgao/bin/sta"), PathBuf::from);
    let pdk_root = std::env::var_os("RUSTSTA_ORACLE_PDK_ROOT")
        .map_or_else(|| PathBuf::from("/Users/cgao/pdks"), PathBuf::from);
    if !sta.is_file() || !pdk_root.is_dir() {
        eprintln!("OpenSTA differential skipped. Set RUSTSTA_OPENSTA and RUSTSTA_ORACLE_PDK_ROOT.");
        return;
    }
    let version = Command::new(&sta).arg("-version").output().unwrap();
    assert!(String::from_utf8_lossy(&version.stdout).contains("3.2.0"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../../.work/g6-opensta-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();

    let mut worst = 0.0_f64;
    let mut count = 0;
    let mut failures = Vec::new();
    for pdk in pdks(&pdk_root) {
        let lib = read_text(&fs::read_to_string(&pdk.path).unwrap(), "pdk.lib").unwrap();
        let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
        for i in 0..23 {
            let case = case(&pdk, i);
            let name = format!("{} case {i}", pdk.family);
            fs::write(root.join("top.v"), &case.verilog).unwrap();
            let mode = if case.mode == CpprMode::SamePin {
                "same_pin"
            } else {
                "same_transition"
            };
            fs::write(root.join("run.tcl"), format!(
                "read_liberty {{{}}}\nread_verilog top.v\nlink_design top\nset sta_crpr_enabled {}\nset sta_crpr_mode {mode}\n{}\nreport_checks -to [get_pins capture/D] -path_delay min_max -format json -digits 12\n",
                pdk.path.display(), u8::from(case.cppr), case.sdc,
            )).unwrap();
            let out = Command::new(&sta)
                .args(["-no_init", "-no_splash", "-exit", "run.tcl"])
                .current_dir(&root)
                .output()
                .unwrap();
            let stdout = String::from_utf8(out.stdout).unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{name}: {stderr}\n{stdout}");
            let json: serde_json::Value = serde_json::from_str(
                &stdout[stdout
                    .find('{')
                    .unwrap_or_else(|| panic!("{name}: {stderr}\n{stdout}"))..],
            )
            .unwrap();
            let nl = netlist(&case.verilog, &lib);
            let frozen = nl.freeze();
            let constraints =
                CompiledConstraints::from_sdc_str(&case.sdc, "top.sdc", &frozen, &corners)
                    .unwrap_or_else(|e| panic!("{name}: {:?}", e.diags));
            // The OpenSTA checks here use the netlist without a selected wire-load model or SPEF.
            let options = AnalysisOptions {
                cppr: case.cppr,
                cppr_mode: case.mode,
                ..AnalysisOptions::ideal()
            };
            let analysis =
                EngineAnalysis::analyze(&frozen, &corners, constraints, &options, Ctx::NONE)
                    .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let c = analysis.find_node("capture/D").unwrap();
            for (bound, actual) in [
                ("min", analysis.default_corner().hold_slack(c)),
                ("max", analysis.default_corner().setup_slack(c)),
            ] {
                let check = json["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|v| v["path_type"] == bound)
                    .unwrap_or_else(|| panic!("{name} {bound}: {stderr}\n{stdout}"));
                let reference = check["slack"].as_f64().unwrap() * 1e9;
                let port_delay =
                    actual.unwrap_or_else(|| panic!("{name} {bound}: no RustSTA slack"));
                let diff = (reference - port_delay).abs() * 1000.0;
                worst = worst.max(diff);
                if diff > 0.30 {
                    let records: Vec<_> = analysis
                        .default_corner()
                        .endpoints
                        .records
                        .iter()
                        .filter(|r| {
                            r.endpoint == c
                                && if bound == "min" {
                                    r.kind.is_hold_family()
                                } else {
                                    r.kind.is_setup_family()
                                }
                        })
                        .map(|r| {
                            (
                                r.slack,
                                r.arrival,
                                r.required,
                                r.launch_clock,
                                r.capture_clock,
                                r.launch_edge,
                                r.capture_edge,
                                r.data_tr,
                            )
                        })
                        .collect();
                    failures.push(format!("{name} {bound}: {diff:.6} ps (OpenSTA {reference:.9} ns, RustSTA {port_delay:.9} ns, CRPR {}, records {records:?})", check["crpr"]));
                }
            }
            count += 1;
        }
    }
    fs::remove_dir_all(&root).unwrap();
    eprintln!(
        "OpenSTA 3.2.0: {count} cases, {} setup/hold comparisons, maximum {worst:.6} ps",
        2 * count
    );
    assert_eq!(count, 69);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn generated_clocks_keep_additive_targets_and_inherit_pin_latency() {
    use ruststa::engine::{
        prop::clocks::ClockModel,
        types::{An, Tr},
    };
    use ruststa_fixtures::liberty::{Variant, library};

    let lib = read_text(&library(Variant::Wt15), "wt.lib").unwrap();
    let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
    let design = netlist(
        "module top(input a, output y); wt_buf_1 u(.A(a), .Y(y)); endmodule",
        &lib,
    );
    let frozen = design.freeze();
    let sdc = "create_clock -name m -period 10 -waveform {1 6} [get_ports a]
        set_clock_latency -source -early 0.3 [get_clocks m]
        set_clock_latency -source -late 0.45 [get_clocks m]
        set_clock_latency -clock m 0.2 [get_pins u/Y]
        create_generated_clock -name g -source [get_pins u/Y] -master_clock m -divide_by 2 -add [get_pins u/Y]
        create_generated_clock -name pass -source [get_ports a] -master_clock m -combinational -add [get_pins u/Y]
        create_generated_clock -name g2 -source [get_pins u/Y] -master_clock g \
            -edges {2 3 4} -edge_shift {0.1 0.2 0.1} [get_ports y]
    ";
    let constraints =
        CompiledConstraints::from_sdc_str(sdc, "chain.sdc", &frozen, &corners).unwrap();
    let result = EngineAnalysis::analyze(
        &frozen,
        &corners,
        constraints,
        &AnalysisOptions::ideal(),
        Ctx::NONE,
    )
    .unwrap();
    let g = result.constraints.clock_by_name("g").unwrap();
    let g2 = result.constraints.clock_by_name("g2").unwrap();
    let pass = result.constraints.clock_by_name("pass").unwrap();
    assert_eq!(g.period_ns, 20.0);
    assert!((g2.period_ns - 20.0).abs() < 1e-12);
    assert_eq!(g2.waveform_ns, [11.1, 21.2]);
    let pin = result.find_node("u/Y").unwrap();
    let clocks = &result.default_corner().clock_model;
    let reached: Vec<_> = clocks.pin_clocks(pin).iter().map(|(id, _)| *id).collect();
    assert_eq!(reached, [g.id, pass.id]);
    assert!((clocks.source_latency(g.id, Tr::Rise, An::Early) - 0.50).abs() < 1e-12);
    assert!((clocks.source_latency(g2.id, Tr::Fall, An::Late) - 0.65).abs() < 1e-12);
}

#[test]
fn ideal_generated_chain_retains_propagated_master_latency() {
    use ruststa::engine::types::{An, Tr};
    use ruststa_fixtures::liberty::{Variant, library};

    let lib = read_text(&library(Variant::Wt15), "wt.lib").unwrap();
    let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
    let design = netlist(
        "module top(input a, output y);
            wire n;
            wt_buf_1 u(.A(a), .Y(n));
            wt_buf_1 v(.A(n), .Y(y));
        endmodule",
        &lib,
    );
    let frozen = design.freeze();
    let sdc = "create_clock -name m -period 10 [get_ports a]
        set_clock_latency -source 0.2 [get_clocks m]
        set_input_transition 0.1 [get_ports a]
        create_generated_clock -name g -source [get_pins u/Y] -master_clock m -combinational [get_pins u/Y]
        create_generated_clock -name g2 -source [get_pins v/Y] -master_clock g -combinational [get_pins v/Y]
        set_clock_latency -clock g 0.1 [get_pins v/Y]
        set_propagated_clock [get_clocks m]
    ";
    let constraints =
        CompiledConstraints::from_sdc_str(sdc, "mixed.sdc", &frozen, &corners).unwrap();
    let analysis = EngineAnalysis::analyze(
        &frozen,
        &corners,
        constraints,
        &AnalysisOptions::ideal(),
        Ctx::NONE,
    )
    .unwrap();
    let clocks = &analysis.default_corner().clock_model;
    let g = analysis.constraints.clock_by_name("g").unwrap().id;
    let g2 = analysis.constraints.clock_by_name("g2").unwrap().id;
    for an in An::ALL {
        for tr in Tr::ALL {
            let first = clocks.source_latency(g, tr, an);
            let second = clocks.source_latency(g2, tr, an);
            assert!(first > 0.2);
            assert!((second - first - 0.1).abs() < 1e-12);
        }
    }
}

#[test]
fn generated_clock_cycles_and_over_depth_are_coded_errors() {
    use ruststa_fixtures::liberty::{Variant, library};
    use std::fmt::Write as _;

    let lib = read_text(&library(Variant::Wt15), "wt.lib").unwrap();
    let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
    let design = netlist(
        "module top(input a, output y); wt_buf_1 u(.A(a), .Y(y)); endmodule",
        &lib,
    );
    let frozen = design.freeze();
    let cyclic = "create_generated_clock -name g -source [get_ports a] -master_clock g2 -combinational -add [get_pins u/Y]
        create_generated_clock -name g2 -source [get_ports a] -master_clock g -combinational -add [get_pins u/Y]";
    let mut over_depth = "create_clock -name g0 -period 10 [get_ports a]\n".to_string();
    for depth in 1..=33 {
        writeln!(over_depth, "create_generated_clock -name g{depth} -source [get_pins u/Y] -master_clock g{} -combinational -add [get_pins u/Y]", depth - 1).unwrap();
    }
    for source in [cyclic, over_depth.as_str()] {
        let err =
            CompiledConstraints::from_sdc_str(source, "bad.sdc", &frozen, &corners).unwrap_err();
        assert!(
            err.diags.iter().any(|d| d.code == "D0121"),
            "{:?}",
            err.diags
        );
    }
}
