// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

mod signoff_support;

use std::sync::Arc;

use rusteda_compute::rc::{Pi, Thresholds};
use rusteda_core::job::Ctx;
use rusteda_formats::{liberty::read_text, spef};
use ruststa::engine::{
    analysis::{AnalysisOptions, EngineAnalysis, ResourceLimits},
    delay::{
        ccs::{Receiver, parse_ccs_library, solve_ccs_pi},
        spef::ParasiticInput,
    },
    input::constr::{CompiledConstraints, CornerLibs},
    types::{An, Tr},
};
use signoff_support::{Scratch, netlist, rustspice, simulate};

const NETLIST: &str = "module top(input a, output y);
    wire n; DRIVER u(.A(a), .Y(n)); RECEIVER v(.A(n), .Y(y)); endmodule";
const SDC: &str = "create_clock -name io -period 10
    set_input_delay -clock io 0 [get_ports a]
    set_input_transition 0.10 [get_ports a]
    set_output_delay -clock io 0 [get_ports y]";
const NEAR: f64 = 0.015;
const WIRE: f64 = 0.016;
const C1: f64 = 0.004;
const C2: f64 = 0.008;
const REFERENCE: f64 = 0.2;

fn curve(r: f64) -> [(f64, f64); 6] {
    let factor = r / 20.0;
    [
        (0.0, 0.0),
        (0.1, 0.018),
        (1.3, 0.018),
        (2.1, 0.006),
        (3.3, 0.006),
        (3.5, 0.0),
    ]
    .map(|(t, i)| (t * factor, i / factor))
}

fn liberty(wave: &[(f64, f64)]) -> String {
    use std::fmt::Write as _;
    let mut groups = String::new();
    let time = wave
        .iter()
        .map(|(t, _)| format!("{:.9}", t + REFERENCE))
        .collect::<Vec<_>>()
        .join(",");
    for (edge, sign) in [("rise", 1.0), ("fall", -1.0)] {
        let current = wave
            .iter()
            .map(|(_, i)| format!("{:.9}", i * sign))
            .collect::<Vec<_>>()
            .join(",");
        writeln!(groups, "output_current_{edge} () {{").unwrap();
        for slew in [0.05, 0.25] {
            for cap in [0.01, 0.06] {
                writeln!(groups, "vector (wave) {{ reference_time : {REFERENCE}; index_1 (\"{slew}\"); index_2 (\"{cap}\"); index_3 (\"{time}\"); values (\"{current}\"); }}").unwrap();
            }
        }
        groups.push_str("}\n");
    }
    format!(
        r#"library (ccs_example) {{
        time_unit : "1ns"; current_unit : "1mA"; capacitive_load_unit (1,pf);
        nom_voltage : 1.0;
        input_threshold_pct_rise : 50; input_threshold_pct_fall : 50;
        output_threshold_pct_rise : 50; output_threshold_pct_fall : 50;
        slew_lower_threshold_pct_rise : 20; slew_lower_threshold_pct_fall : 20;
        slew_upper_threshold_pct_rise : 80; slew_upper_threshold_pct_fall : 80;
        slew_derate_from_library : 1.0;
        output_current_template (wave) {{
            variable_1 : input_net_transition; variable_2 : total_output_net_capacitance;
            variable_3 : time;
        }}
        lu_table_template (delay) {{ variable_1 : input_net_transition; variable_2 : total_output_net_capacitance;
            index_1 ("0.05,0.25"); index_2 ("0.0,0.1"); }}
        cell (DRIVER) {{ area : 1;
            pin (A) {{ direction : input; capacitance : 0.001; }}
            pin (Y) {{ direction : output; function : "A";
                timing () {{ related_pin : "A"; timing_type : combinational;
                    timing_sense : positive_unate;
                    cell_rise (delay) {{ values ("0.1,0.24","0.1,0.24"); }}
                    cell_fall (delay) {{ values ("0.1,0.24","0.1,0.24"); }}
                    rise_transition (delay) {{ values ("0.001,0.001","0.001,0.001"); }}
                    fall_transition (delay) {{ values ("0.001,0.001","0.001,0.001"); }}
                    {groups}
                }}
            }}
        }}
        cell (RECEIVER) {{ area : 1;
            pin (A) {{ direction : input; capacitance : {C1};
                receiver_capacitance () {{
                    receiver_capacitance1_rise (scalar) {{ values ("{C1}"); }}
                    receiver_capacitance2_rise (scalar) {{ values ("{C2}"); }}
                    receiver_capacitance1_fall (scalar) {{ values ("{C1}"); }}
                    receiver_capacitance2_fall (scalar) {{ values ("{C2}"); }}
                }}
            }}
            pin (Y) {{ direction : output; function : "A";
                timing () {{ related_pin : "A"; timing_type : combinational;
                    timing_sense : positive_unate;
                    cell_rise (scalar) {{ values ("0.10"); }}
                    cell_fall (scalar) {{ values ("0.10"); }}
                    rise_transition (scalar) {{ values ("0.02"); }}
                    fall_transition (scalar) {{ values ("0.02"); }}
                }}
            }}
        }}
    }}"#
    )
}

fn extraction(r: f64) -> String {
    format!(
        "*SPEF \"ieee 1481-1999\"
*DESIGN top
*DIVIDER /
*DELIMITER :
*BUS_DELIMITER []
*T_UNIT 1 NS
*C_UNIT 1 PF
*R_UNIT 1 KOHM
*D_NET a 0.001
*CONN
*P a I
*I u:A I
*CAP
1 a 0.001
*RES
1 a u:A 0
*END
*D_NET n {}
*CONN
*I u:Y O
*I v:A I
*CAP
1 u:Y {NEAR}
2 v:A {WIRE}
*RES
1 u:Y v:A {r}
*END
*D_NET y 0.001
*CONN
*P y O
*I v:Y O
*CAP
1 y 0.001
*RES
1 v:Y y 0
*END\n",
        NEAR + WIRE
    )
}

fn pwl(wave: &[(f64, f64)], start: f64) -> String {
    use std::fmt::Write as _;
    let current = wave
        .windows(2)
        .find(|p| p[0].0 <= start && start < p[1].0)
        .map_or(0.0, |p| {
            p[0].1 + (p[1].1 - p[0].1) * (start - p[0].0) / (p[1].0 - p[0].0)
        });
    let mut out = format!("0 {current:.12}m");
    for &(t, i) in wave.iter().filter(|(t, _)| *t > start) {
        write!(out, " {:.12}n {i:.12}m", t - start).unwrap();
    }
    out
}

#[test]
fn ccs_high_resistance_with_receiver_capacitance_matches_rustspice() {
    let work = Scratch::new("g6-ccs");
    let oracle = rustspice();
    let limits = ResourceLimits::default();
    let thresholds = Thresholds {
        lower: 0.2,
        upper: 0.8,
        input: 0.5,
        output: 0.5,
        derate: 1.0,
    };
    let mut worst = 0.0_f64;
    let mut count = 0;
    for (i, r) in [14.0, 20.0, 32.0].into_iter().enumerate() {
        let wave = curve(r);
        let text = liberty(&wave);
        let raw = parse_ccs_library(text.as_bytes(), &limits).unwrap();
        assert_eq!(
            raw.receiver_capacitance("RECEIVER", "A", Tr::Rise, 0.1, 0.02),
            [Some(C1), Some(C2)]
        );
        let lib = read_text(&text, "ccs.lib").unwrap();
        let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
        let design = netlist(NETLIST, &lib);
        let frozen = design.freeze();
        let constraints =
            CompiledConstraints::from_sdc_str(SDC, "top.sdc", &frozen, &corners).unwrap();
        let path = work.deck(&format!("ccs_{i}.lib"), &text);
        let parasitics = vec![Arc::new(ParasiticInput::new(
            "tt",
            Arc::new(spef::read(&extraction(r), spef::Limits::default()).unwrap()),
        ))];
        let options = AnalysisOptions {
            parasitics,
            ..AnalysisOptions::default()
        };
        let nldm =
            EngineAnalysis::analyze(&frozen, &corners, constraints.clone(), &options, Ctx::NONE)
                .unwrap();
        let analysis = EngineAnalysis::analyze(
            &frozen,
            &corners,
            constraints,
            &AnalysisOptions {
                ccs_libs: vec![path],
                ..options
            },
            Ctx::NONE,
        )
        .unwrap();
        let corner = analysis.default_corner();
        assert!(corner.lib.has_ccs());
        let driver = analysis.find_node("u/Y").unwrap();
        let sink = analysis.find_node("v/A").unwrap();
        let arr = |a: &EngineAnalysis<'_>, node, tr: Tr| {
            a.default_corner()
                .node_values
                .arrival(node, 0, tr.index(), An::Late.index())
        };
        let integrated_delay = arr(&analysis, sink.index(), Tr::Rise);
        let nldm_delay = arr(&nldm, sink.index(), Tr::Rise);
        assert!((integrated_delay - nldm_delay).abs() / integrated_delay > 0.1);

        let expected = if let Some(oracle) = &oracle {
            let simulate_piece = |name: &str, far: f64, start: f64, initial: [f64; 2]| {
                let current = pwl(&wave, start);
                let deck = format!(
                    "CCS current source and RC pi\nIout 0 root PWL({current})\nCnear root 0 {NEAR}p\nRwire root far {r}k\nCfar far 0 {far}p\n.ic v(root)={} v(far)={}\n.tran {:.10}n {:.9}n uic\n.end\n",
                    initial[0],
                    initial[1],
                    0.00018 * r / 20.0,
                    4.5 * r / 20.0 - start,
                );
                simulate(oracle, &work, &format!("ccs{i}_{name}"), &deck)
            };
            let pre = simulate_piece("pre", WIRE + C1, 0.0, [0.0, 0.0]);
            let (mid, root_at_mid) = pre.crossing("v(far)", 0.5, "v(root)");
            let post = simulate_piece("post", WIRE + C2, mid, [root_at_mid, 0.5]);
            let root_cross = |trip: f64| {
                if root_at_mid >= trip {
                    pre.crossing("v(root)", trip, "v(root)").0
                } else {
                    mid + post.crossing("v(root)", trip, "v(root)").0
                }
            };
            Some([
                root_cross(0.5),
                mid,
                root_cross(0.8) - root_cross(0.2),
                mid + post.crossing("v(far)", 0.8, "v(far)").0
                    - pre.crossing("v(far)", 0.2, "v(far)").0,
            ])
        } else {
            None
        };
        for tr in Tr::ALL {
            let current = raw
                .current("DRIVER", "A", "Y", "combinational", None, tr)
                .unwrap();
            let timing = solve_ccs_pi(
                current,
                0.1,
                Pi {
                    near: NEAR,
                    far: WIRE + C1,
                    resistance: r,
                },
                Receiver {
                    pre_pf: WIRE + C1,
                    post_pf: WIRE + C2,
                },
                raw.voltage,
                thresholds,
                &limits,
            )
            .unwrap();
            let lane = [
                arr(&analysis, driver.index(), tr),
                arr(&analysis, sink.index(), tr),
                corner.slew(driver, tr, An::Late),
                corner.slew(sink, tr, An::Late),
            ];
            for (driver, engine) in [
                timing.root.delay,
                timing.far.delay,
                timing.root.slew,
                timing.far.slew,
            ]
            .into_iter()
            .zip(lane)
            {
                assert!(
                    (driver - engine).abs() < 1e-10,
                    "solver {driver} ns vs integrated {engine} ns"
                );
            }
            if let Some(spice) = expected {
                for (value, reference) in lane.into_iter().zip(spice) {
                    let err = ((value - reference) / reference).abs() * 100.0;
                    worst = worst.max(err);
                    count += 1;
                    assert!(
                        err <= 2.0,
                        "R={r} kOhm {tr:?}: {value} ns vs {reference} ns ({err}%)"
                    );
                }
            }
        }
    }
    if oracle.is_some() {
        eprintln!(
            "RustSpice CCS: 3 high-resistance nets, {count} delay/slew comparisons, maximum {worst:.6}%"
        );
    }
}
