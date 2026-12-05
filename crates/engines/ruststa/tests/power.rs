// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

mod power_support;

use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusteda_formats::{liberty, sdc, spef};
use ruststa::engine::analysis::AnalysisOptions;
use ruststa::engine::delay::spef::ParasiticInput;
use ruststa::engine::input::constr::{CompiledConstraints, CornerLibs};
use ruststa::engine::power::{
    ActivityInput, PowerLimits, PowerOptions, PowerReport, analyze_power, rbin, saif, vcd,
};
use ruststa::engine::types::NetRow;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../verification/fixtures/power/tiny.lib"
);
const PIPELINE: &str = "module top(input clk, a, output y);
wire q;
FF capture(.CK(clk), .D(a), .Q(q));
BUF output_buffer(.A(q), .Y(y));
endmodule";
const SINGLE: &str = "module top(input a, output y); BUF u(.A(a), .Y(y)); endmodule";

fn approx(value: f64, expected: f64) {
    assert!(
        (value - expected).abs() <= 1e-12 * expected.abs().max(1e-20),
        "{value:e} expected {expected:e}"
    );
}

fn analyze(
    verilog: &str,
    sdc_text: &str,
    options: &PowerOptions,
    timing: &AnalysisOptions,
) -> PowerReport {
    let lib = liberty::read_file(Path::new(FIXTURE)).unwrap();
    let design = power_support::frozen(verilog, &lib);
    let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
    let (constraints, _) = sdc::read_str(sdc_text);
    let constraints = CompiledConstraints::compile(&constraints, &design, &corners).unwrap();
    analyze_power(&design, &corners, constraints, timing, options).unwrap()
}

fn clock(period: u32) -> String {
    format!("create_clock -period {period} [get_ports clk]\nset_load 0.05 [get_ports y]\n")
}

#[test]
fn frequency_mutant_scales_only_dynamic_power() {
    let options = PowerOptions {
        liberty_paths: vec![PathBuf::from(FIXTURE)],
        ..PowerOptions::default()
    };
    let run = |period| {
        analyze(
            PIPELINE,
            &clock(period),
            &options,
            &AnalysisOptions::ideal(),
        )
    };
    let slow = run(20);
    let fast = run(10);
    let (slow, fast) = (&slow.corners[0], &fast.corners[0]);
    assert!(slow.total_switching_w > 0.0 && slow.total_leakage_w > 0.0);
    approx(fast.total_internal_w, 2.0 * slow.total_internal_w);
    approx(fast.total_switching_w, 2.0 * slow.total_switching_w);
    approx(fast.total_leakage_w, slow.total_leakage_w);

    // Input-pin internal power remains when the clock is the only signal that switches.
    let stopped_data = analyze(
        PIPELINE,
        &clock(10),
        &PowerOptions {
            input_activity: 0.0,
            ..options
        },
        &AnalysisOptions::ideal(),
    );
    let stopped_data = &stopped_data.corners[0];
    approx(
        stopped_data.groups.sequential.internal_w,
        4e-12 * (2e9 / 10.0),
    );
    assert_eq!(stopped_data.total_switching_w, 0.0);
}

#[test]
fn spef_cap_mutant_scales_switching_power() {
    let run = |cap: f64| {
        let spef = format!(
            r#"*SPEF "IEEE 1481-1999"
*DESIGN top
*DIVIDER /
*DELIMITER :
*BUS_DELIMITER [ ]
*T_UNIT 1 NS
*C_UNIT 1 PF
*R_UNIT 1 OHM
*D_NET a 0.01
*CONN
*P a I
*I u:A I
*CAP
1 a 0.005
2 u:A 0.005
*RES
1 a u:A 1
*END
*D_NET y {cap}
*CONN
*P y O
*I u:Y O
*CAP
1 u:Y {}
2 y {}
*RES
1 u:Y y 1
*END
"#,
            cap / 2.0,
            cap / 2.0
        );
        let rc = Arc::new(spef::read(&spef, spef::Limits::default()).unwrap());
        let timing = AnalysisOptions {
            parasitics: vec![Arc::new(ParasiticInput::new("tt", rc))],
            ..AnalysisOptions::default()
        };
        analyze(SINGLE, "", &PowerOptions::default(), &timing)
            .corners
            .remove(0)
            .total_switching_w
    };
    let small = run(0.01);
    approx(small, 0.5 * 1e8 * 0.01e-12 * 4.0);
    approx(run(0.02), 2.0 * small);
}

#[test]
fn zero_vcd_mutant_leaves_exact_state_leakage() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/power-oracle");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("zero-{}.vcd", std::process::id()));
    std::fs::write(&path, "$timescale 1ns $end\n$scope module top $end\n$var wire 1 ! clk $end\n$var wire 1 a a $end\n$var wire 1 q q $end\n$var wire 1 y y $end\n$upscope $end\n$enddefinitions $end\n#0\n0!\n0a\n1q\n1y\n#100\n").unwrap();
    let opts = PowerOptions {
        liberty_paths: vec![PathBuf::from(FIXTURE)],
        activity: ActivityInput::Vcd {
            path: path.clone(),
            scope: None,
            window: vcd::Window::default(),
        },
        ..PowerOptions::default()
    };
    let report = analyze(PIPELINE, &clock(10), &opts, &AnalysisOptions::ideal());
    std::fs::remove_file(path).unwrap();
    assert_eq!(report.activity_source, "vcd");
    assert_eq!(report.annotated_nets, 4);
    let corner = &report.corners[0];
    assert_eq!(corner.total_internal_w, 0.0);
    assert_eq!(corner.total_switching_w, 0.0);
    approx(corner.total_leakage_w, 35e-9);
    approx(corner.total_power_w, 35e-9);
}

#[test]
fn tables_use_slew_load_direction_and_liberty_units() {
    let sdc = "set_input_transition -rise 0.1 [get_ports a]\nset_input_transition -fall 0.3 [get_ports a]\nset_load 0.04 [get_ports y]\n";
    let report = analyze(
        SINGLE,
        sdc,
        &PowerOptions::default(),
        &AnalysisOptions::ideal(),
    );
    let corner = &report.corners[0];
    // .1 toggles per 1ns, LUTs in pJ, and no supplemental state tables in the compiled model.
    approx(corner.total_internal_w, 5e7 * (1.14 + 3.34) * 1e-12);
    approx(corner.total_switching_w, 0.5 * 1e8 * 0.04e-12 * 4.0);
    approx(corner.total_leakage_w, 100e-9);
}

#[test]
fn rbin_roundtrip_is_canonical_and_checks_corruption() {
    let mut report = analyze(
        PIPELINE,
        &clock(10),
        &PowerOptions::default(),
        &AnalysisOptions::ideal(),
    );
    let mut other = report.corners[0].clone();
    other.corner = "ff".into();
    report.corners.push(other);
    let limits = PowerLimits::default();
    let bytes = rbin::write(&report, &limits).unwrap();
    let decoded = rbin::read(&bytes, &limits).unwrap();
    assert_eq!(&bytes[..8], b"RPWR0001");
    assert_eq!(decoded.corners[0].corner, "ff");
    assert_eq!(decoded.corners[1].corner, "tt");
    assert_eq!(decoded.corners[1].nominal_voltage_v, 2.0);
    for corner in &decoded.corners {
        for (row, want) in corner.instances.iter().zip(&report.corners[0].instances) {
            assert_eq!(row.name, want.name);
            assert_eq!(row.power, want.power);
        }
    }
    report.corners.reverse();
    report.corners[0].instances.reverse();
    report.wall_ms = 9.9999;
    assert_eq!(bytes, rbin::write(&report, &limits).unwrap());
    assert!(rbin::read(&bytes[..bytes.len() - 3], &limits).is_err());
    let mut corrupt = bytes.clone();
    corrupt[25] ^= 0x80;
    assert!(
        rbin::read(&corrupt, &limits)
            .unwrap_err()
            .to_string()
            .contains("checksum")
    );
    let limited = PowerLimits {
        max_rbin_bytes: bytes.len() - 1,
        ..limits
    };
    assert!(rbin::read(&bytes, &limited).is_err());
}

#[test]
fn streaming_vcd_measures_edges_unknown_values_scope_and_vectors() {
    let text = "$timescale\n10 ps $end\n$scope module tb $end\n$scope module uut $end
$var wire 1 a flag $end
$var wire 3 b bus [0:2] $end
$var wire 3 b alias [0:2] $end
$scope module inner $end
$var wire 1 Q other $end
$upscope $end
$upscope $end
$var wire 1 T flag $end
$upscope $end
$enddefinitions $end
#0 $dumpvars 0a b0 b 0Q 1T $end
#4 1a b011 b
#6 za bxxz b
#8 0a b100
b 1Q
#10 1a
#12 0a b000 b
#16";
    let result = vcd::read(
        BufReader::with_capacity(3, Cursor::new(text)),
        Some("tb/uut"),
        vcd::Window {
            start: 2,
            end: Some(12),
        },
        &PowerLimits::default(),
        |name| match name {
            "flag" => Some(NetRow(0)),
            "bus[0]" | "alias[0]" => Some(NetRow(1)),
            "bus[1]" => Some(NetRow(2)),
            "bus[2]" => Some(NetRow(3)),
            "inner/other" => Some(NetRow(4)),
            _ => None,
        },
    )
    .unwrap();
    let sec = 100e-12;
    assert_eq!(result.len(), 5);
    approx(result[&NetRow(0)].duty, 0.4);
    approx(result[&NetRow(0)].rise_hz, 2.0 / sec);
    approx(result[&NetRow(0)].fall_hz, 1.0 / sec);
    approx(result[&NetRow(1)].duty, 0.4);
    assert_eq!(result[&NetRow(1)].rise_hz, 0.0);
    approx(result[&NetRow(1)].fall_hz, 1.0 / sec);
    approx(result[&NetRow(2)].rise_hz, 1.0 / sec);
    approx(result[&NetRow(2)].duty, 0.2);
    approx(result[&NetRow(3)].duty, 0.2);
    approx(result[&NetRow(4)].duty, 0.4);
}

#[test]
fn streaming_vcd_rejects_truncation_and_enforces_budgets() {
    let header = "$timescale 1ns $end\n$scope module top $end\n$var wire 1 ! a $end\n$upscope $end\n$enddefinitions $end\n";
    let run = |text: &str, limits| {
        vcd::read(
            Cursor::new(text),
            None,
            vcd::Window::default(),
            &limits,
            |_| Some(NetRow(0)),
        )
    };
    for hostile in [
        header.trim_end_matches("$enddefinitions $end\n").to_owned(),
        format!("{header}#0 $dumpvars 0!\n#10"),
        format!("{header}#0 b1"),
        format!("{header}#5 b1\n#10"),
        format!("{header}#10 1!\n#9 0!"),
        format!("{header}#10 b11 !"),
    ] {
        assert!(run(&hostile, PowerLimits::default()).is_err());
    }
    let valid = format!("{header}#0 0!\n#10 1!");
    for limits in [
        PowerLimits {
            max_line_bytes: 10,
            ..PowerLimits::default()
        },
        PowerLimits {
            max_trace_bytes: 50,
            ..PowerLimits::default()
        },
        PowerLimits {
            max_scope_depth: 0,
            ..PowerLimits::default()
        },
        PowerLimits {
            max_signals: 1,
            ..PowerLimits::default()
        },
        PowerLimits {
            max_signal_width: 0,
            ..PowerLimits::default()
        },
    ] {
        assert!(run(&valid, limits).is_err());
    }
}

#[test]
fn streaming_saif_maps_hierarchy_and_validates_counts() {
    let text = r#"(SAIFILE (SAIFVERSION "2.0") (TIMESCALE 10 ps)
 (INSTANCE testbench (INSTANCE top (NET (clk (T0 40) (T1 50) (TX 10) (TC 4)))
   (INSTANCE block (NET (\bus[2] (T0 10) (T1 80) (TZ 10) (TC 3) (IG 0))))))
 (DURATION 100))"#;
    let run = |text: &str| {
        saif::read(
            BufReader::with_capacity(2, Cursor::new(text)),
            "top",
            &PowerLimits::default(),
            |name| match name {
                "clk" => Some(NetRow(0)),
                "block/bus[2]" => Some(NetRow(1)),
                _ => None,
            },
        )
    };
    let result = run(text).unwrap();
    approx(result[&NetRow(0)].duty, 0.5);
    approx(result[&NetRow(0)].density(), 4e9);
    approx(result[&NetRow(1)].duty, 0.8);
    approx(result[&NetRow(1)].density(), 3e9);
    assert!(run(&text.replace("(T1 80)", "(T1 81)")).is_err());
    assert!(run(text.trim_end_matches(')')).is_err());
}
