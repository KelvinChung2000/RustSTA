// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

mod signoff_support;

use std::sync::Arc;

use rusteda_core::job::Ctx;
use rusteda_formats::{liberty::read_text, spef};
use ruststa::engine::{
    analysis::{AnalysisOptions, EngineAnalysis, ResourceLimits, ScenarioSpec},
    delay::{
        crosstalk::{CrosstalkReport, extract_spef_couplings},
        spef::ParasiticInput,
    },
    input::constr::{CompiledConstraints, CornerLibs},
    types::{An, Tr},
};
use signoff_support::{Scratch, netlist, rustspice, simulate};

const NETLIST: &str = "module top(input v, input a, output y, output z);
    BUF u(.A(v), .Y(y)); BUF w(.A(a), .Y(z)); endmodule";
const SDC: &str = "create_clock -name io -period 10
    set_input_delay -clock io 0.100 [get_ports {a v}]
    set_input_transition 0.0012 [get_ports {a v}]
    set_output_delay -clock io 0.10 [get_ports {y z}]";

fn liberty(name: &str, delay: f64) -> String {
    format!(
        r#"library ({name}) {{
        time_unit : "1ns"; capacitive_load_unit (1,pf);
        input_threshold_pct_rise : 50; input_threshold_pct_fall : 50;
        output_threshold_pct_rise : 50; output_threshold_pct_fall : 50;
        slew_lower_threshold_pct_rise : 20; slew_lower_threshold_pct_fall : 20;
        slew_upper_threshold_pct_rise : 80; slew_upper_threshold_pct_fall : 80;
        cell (BUF) {{ area : 1;
            pin (A) {{ direction : input; capacitance : 0.0; }}
            pin (Y) {{ direction : output; function : "A";
                timing () {{ related_pin : "A"; timing_type : combinational;
                    timing_sense : positive_unate;
                    cell_rise (scalar) {{ values ("{delay}"); }}
                    cell_fall (scalar) {{ values ("{delay}"); }}
                    rise_transition (scalar) {{ values ("0.10"); }}
                    fall_transition (scalar) {{ values ("0.10"); }}
                }}
            }}
        }}
    }}"#
    )
}

fn extraction(r: f64, ground: f64, coupling: f64) -> String {
    let total = ground + coupling;
    format!(
        "*SPEF \"ieee 1481-1999\"
*DESIGN top
*DIVIDER /
*DELIMITER :
*BUS_DELIMITER []
*T_UNIT 1 NS
*C_UNIT 1 PF
*R_UNIT 1 KOHM
*NAME_MAP
*1 v
*2 a
*3 u
*4 w
*D_NET *1 {total}
*CONN
*P *1 I
*I *3:A I
*CAP
1 *3:A {ground}
2 *3:A *4:A {coupling}
*RES
1 *1 *3:A {r}
*END
*D_NET *2 {total}
*CONN
*P *2 I
*I *4:A I
*CAP
1 *4:A {ground}
2 *4:A *3:A {coupling}
*RES
1 *2 *4:A {r}
*END
*D_NET y 0.001
*CONN
*P y O
*I *3:Y O
*CAP
1 y 0.001
*RES
1 *3:Y y 0
*END
*D_NET z 0.001
*CONN
*P z O
*I *4:Y O
*CAP
1 z 0.001
*RES
1 *4:Y z 0
*END\n"
    )
}

fn parasitics(name: &str, rc: &str) -> Arc<ParasiticInput> {
    let parsed = Arc::new(spef::read(rc, spef::Limits::default()).unwrap());
    // Exercise the alternate spelling in the independent coupling reader, including both
    // orientations and mapped instance pins.
    let raw = rc.replace("2 *3:A *4:A", "*C 2 *3:A *4:A");
    let couplings = extract_spef_couplings(raw.as_bytes(), &ResourceLimits::default()).unwrap();
    Arc::new(ParasiticInput::new(name, parsed).with_couplings(couplings))
}

#[test]
fn three_by_three_scenario_matrix_is_deterministic() {
    let libs = ["ff", "tt", "ss"].map(|pvt| {
        let speed = match pvt {
            "ff" => 0.12,
            "tt" => 0.19,
            _ => 0.24,
        };
        read_text(&liberty(pvt, speed), pvt).unwrap()
    });
    let pvt = ["ff", "tt", "ss"];
    let rc = ["min", "nom", "max"];
    let corners = pvt
        .iter()
        .zip(&libs)
        .map(|(&n, l)| CornerLibs::new(n, std::slice::from_ref(l)))
        .collect::<Vec<_>>();
    let netlist = netlist(NETLIST, &libs[0]);
    let frozen = netlist.freeze();
    let constraints = CompiledConstraints::from_sdc_str(SDC, "top.sdc", &frozen, &corners).unwrap();
    let opts = AnalysisOptions {
        scenarios: pvt
            .iter()
            .flat_map(|&pvt| {
                rc.map(|rc| ScenarioSpec {
                    name: format!("{pvt}_{rc}"),
                    pvt_corner: pvt.into(),
                    rc_corner: Some(rc.into()),
                })
            })
            .collect(),
        parasitics: rc
            .iter()
            .zip([4.0, 10.0, 18.0])
            .map(|(&n, r)| parasitics(n, &extraction(r, 0.02, 0.0)))
            .collect(),
        ..AnalysisOptions::default()
    };
    let run = |options: &AnalysisOptions| {
        EngineAnalysis::analyze(&frozen, &corners, constraints.clone(), options, Ctx::NONE).unwrap()
    };
    let first = run(&opts);
    let other_opts = AnalysisOptions {
        concurrent_corners: true,
        ..opts.clone()
    };
    let multi = rayon::ThreadPoolBuilder::new()
        .num_threads(9)
        .build()
        .unwrap()
        .install(|| run(&other_opts));
    assert_eq!(
        first.scope.corners,
        [
            "ff_min", "ff_nom", "ff_max", "tt_min", "tt_nom", "tt_max", "ss_min", "ss_nom",
            "ss_max"
        ]
    );
    assert_eq!(first.scope.corners, multi.scope.corners);
    let out = first.find_node("y").unwrap();
    for triple in first.corners.as_chunks::<3>().0 {
        assert!(Arc::ptr_eq(&triple[0].lib, &triple[2].lib));
        let delay = triple
            .iter()
            .map(|c| {
                c.node_values
                    .arrival(out.index(), 0, Tr::Rise.index(), An::Late.index())
            })
            .collect::<Vec<_>>();
        assert!(delay[0] < delay[1] && delay[1] < delay[2], "{delay:?}");
    }
    for (a, b) in first.corners.iter().zip(&multi.corners) {
        assert_eq!(a.node_values.arr, b.node_values.arr);
        assert_eq!(a.node_values.pred, b.node_values.pred);
    }
}

#[test]
fn crosstalk_on_a_propagated_clock_keeps_launch_tags_stable() {
    use ruststa::engine::prop::clocks::ClockModel;

    let lib = read_text(&liberty("tt", 0.17), "tt.lib").unwrap();
    let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
    let design = netlist(NETLIST, &lib);
    let frozen = design.freeze();
    let sdc = "create_clock -name io -period 10
        create_clock -name clk -period 10 -waveform {0.1 5.1} [get_ports v]
        set_input_delay -clock io 0.100 [get_ports a]
        set_input_transition 0.0012 [get_ports {a v}]
        set_output_delay -clock io 0.10 [get_ports {y z}]
        set_propagated_clock [get_clocks clk]";
    let constraints = CompiledConstraints::from_sdc_str(sdc, "top.sdc", &frozen, &corners).unwrap();
    let options = AnalysisOptions {
        parasitics: vec![parasitics("tt", &extraction(10.0, 0.044, 0.006))],
        ..AnalysisOptions::default()
    };
    let baseline =
        EngineAnalysis::analyze(&frozen, &corners, constraints.clone(), &options, Ctx::NONE)
            .unwrap();
    let analysis = EngineAnalysis::analyze(
        &frozen,
        &corners,
        constraints,
        &AnalysisOptions {
            crosstalk: true,
            ..options
        },
        Ctx::NONE,
    )
    .unwrap();
    let pin = analysis.find_node("u/A").unwrap();
    let clk = analysis.constraints.clock_by_name("clk").unwrap().id;
    let latency = |a: &EngineAnalysis<'_>, an| {
        a.default_corner()
            .clock_model
            .arrival(clk, Tr::Rise, pin, Tr::Rise, an)
            .unwrap()
            .latency
    };
    assert_eq!(latency(&baseline, An::Late), latency(&baseline, An::Early));
    assert!(
        baseline
            .default_corner()
            .tags
            .iter()
            .all(|(_, tag)| tag.launch.is_none()),
        "{:?}",
        baseline.default_corner().tags.as_slice()
    );
    let victim = analysis
        .default_corner()
        .crosstalk
        .iter()
        .find(|report| report.victim_net == "v")
        .unwrap();
    assert!(victim.delta_delay_late_ns > 0.0);
    assert!(victim.delta_delay_early_ns < 0.0);
    for (an, report) in [
        (An::Late, victim.delta_delay_late_ns),
        (An::Early, victim.delta_delay_early_ns),
    ] {
        assert!((report - (latency(&analysis, an) - latency(&baseline, an))).abs() < 1e-12);
    }
}

#[test]
fn coupling_mutants_match_rustspice() {
    let lib = read_text(&liberty("tt", 0.17), "tt.lib").unwrap();
    let corners = [CornerLibs::new("tt", std::slice::from_ref(&lib))];
    let netlist = netlist(NETLIST, &lib);
    let frozen = netlist.freeze();
    let constraints = CompiledConstraints::from_sdc_str(SDC, "top.sdc", &frozen, &corners).unwrap();
    let oracle = rustspice();
    let work = Scratch::new("g6-si");
    let mut previous = (0.0, 0.0);
    let mut worst = 0.0_f64;
    let r = 10.0;
    for (i, cap) in [0.002, 0.006, 0.012, 0.024].into_iter().enumerate() {
        // Keep the grounded annotation fixed while converting ground capacitance
        // into physical inter-net capacitors, so absolute late/early movement is visible.
        let ground = 0.05 - cap;
        let rc = extraction(r, ground, cap);
        let opts = AnalysisOptions {
            parasitics: vec![parasitics("tt", &rc)],
            ..Default::default()
        };
        let baseline =
            EngineAnalysis::analyze(&frozen, &corners, constraints.clone(), &opts, Ctx::NONE)
                .unwrap();
        let result = EngineAnalysis::analyze(
            &frozen,
            &corners,
            constraints.clone(),
            &AnalysisOptions {
                crosstalk: true,
                ..opts
            },
            Ctx::NONE,
        )
        .unwrap();
        let sink = result.find_node("u/A").unwrap();
        let arr = |a: &EngineAnalysis<'_>, an: An| {
            a.default_corner()
                .node_values
                .arrival(sink.index(), 0, Tr::Rise.index(), an.index())
        };
        let late = arr(&result, An::Late) - arr(&baseline, An::Late);
        let early = arr(&result, An::Early) - arr(&baseline, An::Early);
        assert!(
            late > previous.0 && early < previous.1,
            "{cap}: {late}, {early} vs {previous:?}"
        );
        previous = (late, early);
        let report: &CrosstalkReport = result
            .default_corner()
            .crosstalk
            .iter()
            .find(|r| r.victim_net == "v")
            .unwrap();
        assert_eq!(report.aggressor_nets, ["a"]);
        assert_eq!(report.total_coupling_pf, cap);
        assert!((report.delta_delay_late_ns - late).abs() < 1e-12);
        assert!((report.delta_delay_early_ns - early).abs() < 1e-12);
        assert!(report.glitch_peak_v > 0.0);

        if let Some(oracle) = &oracle {
            let run = |suffix: &str, driving: &str, caps: &str| {
                let circuit = format!(
                    "SI coupling\nVv pv 0 PWL(0 0 .099n 0 .101n 1)\n{driving}\nRv pv v {r}k\nRa pa a {r}k\n{caps}\n.tran .0001n 1.5n\n.end\n"
                );
                simulate(oracle, &work, &format!("cap{i}_{suffix}"), &circuit)
                    .crossing("v(v)", 0.5, "v(v)")
                    .0
            };
            let grounded = ground + cap;
            let same = "Va pa 0 PWL(0 0 .099n 0 .101n 1)";
            let opposite = "Va pa 0 PWL(0 1 .099n 1 .101n 0)";
            let passive = format!("Cv v 0 {ground}p\nCa a 0 {ground}p\nCc v a {cap}p");
            let base = run(
                "base",
                same,
                &format!("Cv v 0 {grounded}p\nCa a 0 {grounded}p"),
            );
            for (sta, spice) in [
                (late, run("late", opposite, &passive) - base),
                (early, run("early", same, &passive) - base),
            ] {
                let error = ((sta - spice) / spice).abs() * 100.0;
                worst = worst.max(error);
                assert!(error <= 5.0, "C={cap}pF: {sta} ns vs {spice} ns ({error}%)");
            }
        }
    }
    if oracle.is_some() {
        eprintln!(
            "RustSpice crosstalk: 4 capacitance mutants, 8 delay comparisons, maximum {worst:.6}%"
        );
    }
}
