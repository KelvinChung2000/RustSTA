// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Differential power verification against the installed OpenSTA 3.2.0 binary.
//! Override the default installation with RUSTSTA_POWER_OPENSTA and the three
//! RUSTSTA_POWER_*_LIB paths. With RUSTSTA_REQUIRE_POWER_ORACLE=1, missing tools fail.

mod power_support;

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusteda_formats::{liberty, sdc};
use ruststa::engine::analysis::AnalysisOptions;
use ruststa::engine::input::constr::{CompiledConstraints, CornerLibs};
use ruststa::engine::power::{ActivityInput, PowerOptions, analyze_power, vcd};

struct Pdk {
    name: &'static str,
    env: &'static str,
    package: &'static str,
    file: &'static str,
    cell_prefix: &'static str,
    flop: &'static str,
    flop_reset: &'static str,
    buffer_input: &'static str,
    buffer_output: &'static str,
    inverter_output: &'static str,
    logic_a: &'static str,
    logic_b: &'static str,
    nand_output: &'static str,
}

const SKY130: Pdk = Pdk {
    name: "SKY130A",
    env: "RUSTSTA_POWER_SKY130_LIB",
    package: "sky130",
    file: "sky130_fd_sc_hd__tt_025C_1v80.lib",
    cell_prefix: "sky130_fd_sc_hd__",
    flop: "dfxtp_1",
    flop_reset: "",
    buffer_input: "A",
    buffer_output: "X",
    inverter_output: "Y",
    logic_a: "A",
    logic_b: "B",
    nand_output: "Y",
};
const IHP: Pdk = Pdk {
    name: "IHP SG13G2",
    env: "RUSTSTA_POWER_IHP_LIB",
    package: "ihp-open-pdk",
    file: "sg13g2_stdcell_typ_1p20V_25C.lib",
    cell_prefix: "sg13g2_",
    flop: "dfrbpq_1",
    flop_reset: ", .RESET_B(1'b1)",
    buffer_input: "A",
    buffer_output: "X",
    inverter_output: "Y",
    logic_a: "A",
    logic_b: "B",
    nand_output: "Y",
};
const GF180: Pdk = Pdk {
    name: "GF180MCU D",
    env: "RUSTSTA_POWER_GF180_LIB",
    package: "gf180mcu",
    file: "gf180mcu_fd_sc_mcu7t5v0__tt_025C_3v30.lib",
    cell_prefix: "gf180mcu_fd_sc_mcu7t5v0__",
    flop: "dffq_1",
    flop_reset: "",
    buffer_input: "I",
    buffer_output: "Z",
    inverter_output: "ZN",
    logic_a: "A1",
    logic_b: "A2",
    nand_output: "ZN",
};

const SDC: &str = r"
create_clock -name clk -period 40 [get_ports clk]
set_clock_transition 0.11 [get_clocks clk]
set_input_transition -rise 0.075 [get_ports a]
set_input_transition -fall 0.12 [get_ports a]
set_load 0.012 [get_ports y]
";

fn installations(path: &Path) -> Vec<PathBuf> {
    let mut list: Vec<_> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    list.sort();
    list
}

fn find_lib(pdk: &Pdk, home: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(pdk.env) {
        let path = PathBuf::from(path);
        assert!(path.is_file(), "{} does not name a Liberty file", pdk.env);
        return Some(path);
    }
    let root = std::env::var_os("RUSTEDA_PDK_DIR").map_or_else(|| home.join("pdks"), PathBuf::from);
    let canonical = root.join(pdk.file);
    if canonical.is_file() {
        return Some(canonical);
    }
    for install in installations(&root.join(pdk.package)) {
        let root = install.join("root");
        let path = match pdk.package {
            "sky130" => {
                let paths = installations(&root.join("ciel/sky130/versions"));
                let Some(path) = paths
                    .into_iter()
                    .map(|version| {
                        version
                            .join("sky130A/libs.ref/sky130_fd_sc_hd/lib")
                            .join(pdk.file)
                    })
                    .find(|path| path.is_file())
                else {
                    continue;
                };
                path
            }
            "ihp-open-pdk" => root
                .join("ihp-sg13g2/libs.ref/sg13g2_stdcell/lib")
                .join(pdk.file),
            _ => root
                .join("share/pdk/gf180mcuD/libs.ref/gf180mcu_fd_sc_mcu7t5v0/lib")
                .join(pdk.file),
        };
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn opensta_outputs(binary: &Path, dir: &Path, script: &str) -> String {
    fs::write(dir.join("oracle.tcl"), script).unwrap();
    let result = Command::new(binary)
        .args(["-no_init", "-exit", "oracle.tcl"])
        .current_dir(dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8(result.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        result.status.success() && !stdout.contains("Error:") && !stderr.contains("Error:"),
        "{stdout}\n{stderr}"
    );
    stdout
}

fn verilog(pdk: &Pdk) -> String {
    let c = pdk.cell_prefix;
    let (b_in, b_out) = (pdk.buffer_input, pdk.buffer_output);
    let (a, b) = (pdk.logic_a, pdk.logic_b);
    let inv = pdk.inverter_output;
    let nand = pdk.nand_output;
    let (ff, reset) = (pdk.flop, pdk.flop_reset);
    format!(
        "
module top(input clk, a, output y);
wire ck, d0, q0, d1, q1, d2, q2, out_n;
{c}buf_1 clock_buffer(.{b_in}(clk), .{b_out}(ck));
{c}buf_1 data_buffer(.{b_in}(a), .{b_out}(d0));
{c}{ff} ff0(.CLK(ck), .D(d0), .Q(q0){reset});
{c}inv_1 invert(.{b_in}(q0), .{inv}(d1));
{c}{ff} ff1(.CLK(ck), .D(d1), .Q(q1){reset});
{c}buf_1 relay(.{b_in}(q1), .{b_out}(d2));
{c}{ff} ff2(.CLK(ck), .D(d2), .Q(q2){reset});
{c}nand2_1 output_gate(.{a}(q2), .{b}(1'b1), .{nand}(out_n));
{c}buf_1 output_buffer(.{b_in}(out_n), .{b_out}(y));
endmodule
"
    )
}

fn write_trace() -> String {
    // Repeated serial data with the starting register state taken from the previous period.
    // Balanced end states ensure equal counts for both transition directions at every pin.
    let bits = [
        false, false, true, false, true, true, true, false, false, false, true, true, false, true,
        false, true,
    ];
    const SIGNALS: [(&str, char); 11] = [
        ("clk", '!'),
        ("ck", '"'),
        ("a", '#'),
        ("d0", '%'),
        ("q0", '&'),
        ("d1", '\''),
        ("q1", '('),
        ("d2", ')'),
        ("q2", '*'),
        ("out_n", '+'),
        ("y", ','),
    ];
    let mut trace =
        String::from("$timescale 1 ns $end\n$scope module tb $end\n$scope module dut $end\n");
    for (name, id) in SIGNALS {
        writeln!(trace, "$var wire 1 {id} {name} $end").unwrap();
    }
    trace.push_str("$upscope $end\n$upscope $end\n$enddefinitions $end\n");
    let values = |clock, data, [q0, q1, q2]: [bool; 3]| {
        [clock, clock, data, data, q0, !q0, q1, q1, q2, !q2, !q2]
    };
    let mut shift = [
        bits[bits.len() - 1],
        !bits[bits.len() - 2],
        !bits[bits.len() - 3],
    ];
    let mut prior = None;
    let mut write = |t, clock, data, shift| {
        writeln!(trace, "#{t}").unwrap();
        let now = values(clock, data, shift);
        for (index, ((_, id), value)) in SIGNALS.into_iter().zip(now).enumerate() {
            if prior.is_none_or(|previous: [bool; 11]| previous[index] != value) {
                writeln!(trace, "{}{id}", u8::from(value)).unwrap();
            }
        }
        prior = Some(now);
    };
    let mut data = bits[bits.len() - 1];
    write(0, false, data, shift);
    for (n, bit) in bits.into_iter().cycle().take(64).enumerate() {
        write(n * 40 + 5, false, bit, shift);
        data = bit;
        write(n * 40 + 20, true, data, shift);
        shift = [data, !shift[0], shift[1]];
        write(n * 40 + 21, true, data, shift);
        write(n * 40 + 40, false, data, shift);
    }
    trace
}

fn compare(pdk: &Pdk) {
    let required = std::env::var_os("RUSTSTA_REQUIRE_POWER_ORACLE").is_some();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let binary = std::env::var_os("RUSTSTA_POWER_OPENSTA")
        .map_or_else(|| home.join("bin/sta"), PathBuf::from);
    let Some(path) = find_lib(pdk, &home).filter(|_| binary.is_file()) else {
        assert!(
            !required,
            "missing OpenSTA 3.2.0 or {} Liberty installation",
            pdk.name
        );
        eprintln!(
            "{} power differential skipped (OpenSTA or PDK unavailable)",
            pdk.name
        );
        return;
    };
    let version = Command::new(&binary).arg("-version").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), "3.2.0");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/power-oracle")
        .join(format!("{}-{}", pdk.package, std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let verilog = verilog(pdk);
    fs::write(dir.join("top.v"), &verilog).unwrap();
    fs::write(dir.join("activity.vcd"), write_trace()).unwrap();
    let script = format!(
        "read_liberty {{{}}}\nread_verilog top.v\nlink_design top\n{SDC}\nreport_power -digits 10\nreport_power -instances [get_cells *] -digits 10\nread_vcd -scope tb/dut activity.vcd\nreport_power -digits 10\nreport_power -instances [get_cells *] -digits 10\nexit\n",
        path.display()
    );
    let stdout = opensta_outputs(&binary, &dir, &script);
    let results: Vec<[f64; 4]> = stdout
        .lines()
        .filter_map(|line| {
            let mut words = line.split_ascii_whitespace();
            if words.next()? != "Total" {
                return None;
            }
            Some(std::array::from_fn(|_| {
                words.next().unwrap().parse().unwrap()
            }))
        })
        .collect();
    assert_eq!(results.len(), 2, "{stdout}");

    let lib =
        liberty::read_file(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let netlist = power_support::frozen(&verilog, &lib);
    let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
    let (sdc, parse_diags) = sdc::read_str(SDC);
    assert!(parse_diags.is_empty(), "{parse_diags:?}");
    let checks = [
        ("vectorless", ActivityInput::Vectorless),
        (
            "VCD",
            ActivityInput::Vcd {
                path: dir.join("activity.vcd"),
                scope: Some("tb/dut".into()),
                window: vcd::Window::default(),
            },
        ),
    ];
    for ((source, activity), expected) in checks.into_iter().zip(results) {
        let constraints = CompiledConstraints::compile(&sdc, &netlist, &corners).unwrap();
        let report = analyze_power(
            &netlist,
            &corners,
            constraints,
            &AnalysisOptions::default(),
            &PowerOptions {
                liberty_paths: vec![path.clone()],
                activity,
                ..PowerOptions::default()
            },
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        let corner = &report.corners[0];
        let ours = [
            corner.total_internal_w,
            corner.total_switching_w,
            corner.total_leakage_w,
            corner.total_power_w,
        ];
        let pct: [f64; 4] = std::array::from_fn(|index| {
            (ours[index] - expected[index]).abs() / expected[index] * 100.0
        });
        eprintln!(
            "{} {source} errors (%) {pct:.5?}  OpenSTA {expected:?}  RustSTA {ours:?}",
            pdk.name
        );
        if !pct.iter().all(|&error| error <= 1.0) {
            for item in &corner.instances {
                eprintln!("{} {:?}", item.name, item.power);
            }
            panic!(
                "{} {source} exceeded 1.0% relative error\n{stdout}",
                pdk.name
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sky130a() {
    compare(&SKY130);
}

#[test]
fn ihp_sg13g2() {
    compare(&IHP);
}

#[test]
fn gf180mcu_d() {
    compare(&GF180);
}
