// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Arc slack and criticality of a timing session against hand-computed values, the per-pin
//! slacks and the full analysis (`STA-REQ-0912` to `STA-REQ-0917`).

mod support;

use std::collections::BTreeMap;

use rusteda_core::liberty::Library;
use rusteda_formats::liberty::read_text;
use ruststa::engine::analysis::AnalysisOptions;
use ruststa::engine::delay::annotate::{ArcDelays, DelayAnnotations};
use ruststa::engine::graph::DisableReason;
use ruststa::engine::incr::{
    ArcTiming, ArcTimingRow, ArcTimingTable, SessionNodeKey, TimingSession,
};
use ruststa::engine::types::{An, ClockId, NodeId, Tr};
use ruststa_fixtures::liberty::{Variant, library};
use support::legacy_import::read_structural_netlist;
use support::mutate::{LibCatalog, Shape, build_netlist, exception_sdc, parse_sdc};

const CHAIN: &str = "module top(input clk, input a, output y);
  wire n1;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_buf_1 u2(.A(n1), .Y(y));
endmodule";

const CHAIN_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 1 -clock clk [get_ports a]
set_output_delay -max 2 -clock clk [get_ports y]
set_output_delay -min 0 -clock clk [get_ports y]
";

const CHAIN_DELAYS: &[Arc] = &[
    ("a", "u1/A", 0.25, 0.5),
    ("u1/A", "u1/Y", 0.5, 1.0),
    ("u1/Y", "u2/A", 0.125, 0.25),
    ("u2/A", "u2/Y", 0.75, 1.5),
    ("u2/Y", "y", 0.125, 0.25),
];

const CROSS: &str = "module top(input clka, input clkb, input a, output ya, output yb);
  wire n1;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_buf_1 u2(.A(n1), .Y(ya));
  wt_buf_1 u3(.A(n1), .Y(yb));
endmodule";

const CROSS_SDC: &str = "create_clock -name ca -period 10 [get_ports clka]
create_clock -name cb -period 4 [get_ports clkb]
set_input_delay 0 -clock ca [get_ports a]
set_output_delay -max 1 -clock ca [get_ports ya]
set_output_delay -max 0.5 -clock cb [get_ports yb]
";

const CROSS_DELAYS: &[Arc] = &[
    ("a", "u1/A", 0.0625, 0.125),
    ("u1/A", "u1/Y", 0.125, 0.25),
    ("u1/Y", "u2/A", 0.0625, 0.125),
    ("u2/A", "u2/Y", 0.25, 0.5),
    ("u2/Y", "ya", 0.0625, 0.125),
    ("u1/Y", "u3/A", 0.03125, 0.0625),
    ("u3/A", "u3/Y", 0.125, 0.25),
    ("u3/Y", "yb", 0.03125, 0.0625),
];

const EXC: &str =
    "module top(input clk, input a, input b, input c, output ya, output yb, output yc);
  wt_buf_1 u1(.A(a), .Y(ya));
  wt_buf_1 u2(.A(b), .Y(yb));
  wt_buf_1 u3(.A(c), .Y(yc));
endmodule";

const EXC_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 0 -clock clk [get_ports {a b c}]
set_output_delay -max 1 -clock clk [get_ports {ya yb yc}]
set_multicycle_path 2 -setup -to [get_ports ya]
set_false_path -to [get_ports yb]
";

const EXC_DELAYS: &[Arc] = &[
    ("a", "u1/A", 0.25, 0.5),
    ("u1/A", "u1/Y", 0.5, 1.0),
    ("u1/Y", "ya", 0.25, 0.5),
    ("b", "u2/A", 0.25, 0.5),
    ("u2/A", "u2/Y", 0.5, 1.0),
    ("u2/Y", "yb", 0.25, 0.5),
    ("c", "u3/A", 0.25, 0.5),
    ("u3/A", "u3/Y", 0.5, 1.0),
    ("u3/Y", "yc", 0.25, 0.5),
];

const RECONVERGENT: &str = "module top(input clk, input a, input sel, output y);
  wire n0, n1;
  wt_buf_1 u0(.A(a), .Y(n0));
  wt_buf_1 u1(.A(n0), .Y(n1));
  wt_mux2_1 m1(.A(n1), .B(n0), .S(sel), .Y(y));
endmodule";

const RECONVERGENT_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 0 -clock clk [get_ports a]
set_output_delay -max 1 -clock clk [get_ports y]
";

const RECONVERGENT_DELAYS: &[Arc] = &[
    ("a", "u0/A", 0.125, 0.25),
    ("u0/A", "u0/Y", 0.25, 0.5),
    ("u0/Y", "u1/A", 0.125, 0.25),
    ("u1/A", "u1/Y", 0.5, 1.0),
    ("u1/Y", "m1/A", 0.125, 0.25),
    ("u0/Y", "m1/B", 0.0625, 0.125),
    ("m1/A", "m1/Y", 0.25, 0.5),
    ("m1/B", "m1/Y", 0.25, 0.5),
    ("m1/Y", "y", 0.125, 0.25),
];

const LATCH: &str = "module top(input clk, input a, output y);
  wire n1;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_dlatch_p l1(.G(clk), .D(n1), .Q(y));
endmodule";

const LATCH_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 6 -clock clk [get_ports a]
set_output_delay 0 -clock clk [get_ports y]
";

const LATCH_DELAYS: &[Arc] = &[
    ("a", "u1/A", 0.0625, 0.125),
    ("u1/A", "u1/Y", 0.125, 0.25),
    ("u1/Y", "l1/D", 0.0625, 0.125),
    ("l1/D", "l1/Q", 0.5, 0.75),
    ("l1/Q", "y", 0.0625, 0.125),
];

fn latch_fall_sdc() -> String {
    LATCH_SDC.replace(
        "-clock clk [get_ports a]",
        "-clock clk -clock_fall [get_ports a]",
    )
}

type Arc = (&'static str, &'static str, f64, f64);

#[derive(Debug, Clone, Copy)]
enum Expect {
    Timed {
        setup: f64,
        criticality: f64,
        hold: Option<f64>,
    },
    Unconstrained,
    NoArrival,
    Disabled(DisableReason),
}

struct Case {
    name: &'static str,
    netlist: &'static str,
    sdc: String,
    delays: &'static [Arc],
    rows: Vec<(&'static str, &'static str, Expect)>,
}

fn timed(setup: f64, criticality: f64) -> Expect {
    Expect::Timed {
        setup,
        criticality,
        hold: None,
    }
}

fn cases() -> Vec<Case> {
    let chain = Expect::Timed {
        setup: 3.5,
        criticality: 0.5625,
        hold: Some(2.75),
    };
    let multicycle = timed(17.0, 1.0 - 17.0 / 19.0);
    let single = timed(7.0, 1.0 - 7.0 / 19.0);
    let via_u1 = timed(6.0, 1.0 - 6.0 / 9.0);
    let via_b = timed(7.375, 1.0 - 7.375 / 9.0);
    vec![
        Case {
            name: "STA-REQ-0914 STA-REQ-0915 STA-REQ-0916 single domain",
            netlist: CHAIN,
            sdc: CHAIN_SDC.to_owned(),
            delays: CHAIN_DELAYS,
            rows: vec![
                ("a", "u1/A", chain),
                ("u1/A", "u1/Y", chain),
                ("u1/Y", "u2/A", chain),
                ("u2/A", "u2/Y", chain),
                ("u2/Y", "y", chain),
            ],
        },
        Case {
            name: "STA-REQ-0914 STA-REQ-0916 two domains with a cross-domain path",
            netlist: CROSS,
            sdc: CROSS_SDC.to_owned(),
            delays: CROSS_DELAYS,
            rows: vec![
                ("a", "u1/A", timed(0.75, 0.5)),
                ("u1/A", "u1/Y", timed(0.75, 0.5)),
                ("u1/Y", "u2/A", timed(7.875, 0.125)),
                ("u2/A", "u2/Y", timed(7.875, 0.125)),
                ("u2/Y", "ya", timed(7.875, 0.125)),
                ("u1/Y", "u3/A", timed(0.75, 0.5)),
                ("u3/A", "u3/Y", timed(0.75, 0.5)),
                ("u3/Y", "yb", timed(0.75, 0.5)),
            ],
        },
        Case {
            name: "STA-REQ-0913 STA-REQ-0915 multicycle and false path",
            netlist: EXC,
            sdc: EXC_SDC.to_owned(),
            delays: EXC_DELAYS,
            rows: vec![
                ("a", "u1/A", multicycle),
                ("u1/A", "u1/Y", multicycle),
                ("u1/Y", "ya", multicycle),
                ("b", "u2/A", Expect::Unconstrained),
                ("u2/A", "u2/Y", Expect::Unconstrained),
                ("u2/Y", "yb", Expect::Unconstrained),
                ("c", "u3/A", single),
                ("u3/A", "u3/Y", single),
                ("u3/Y", "yc", single),
            ],
        },
        Case {
            name: "STA-REQ-0913 STA-REQ-0914 reconvergent paths",
            netlist: RECONVERGENT,
            sdc: RECONVERGENT_SDC.to_owned(),
            delays: RECONVERGENT_DELAYS,
            rows: vec![
                ("a", "u0/A", via_u1),
                ("u0/A", "u0/Y", via_u1),
                ("u0/Y", "u1/A", via_u1),
                ("u1/A", "u1/Y", via_u1),
                ("u1/Y", "m1/A", via_u1),
                ("u0/Y", "m1/B", via_b),
                ("m1/A", "m1/Y", via_u1),
                ("m1/B", "m1/Y", via_b),
                ("m1/Y", "y", via_u1),
                ("sel", "m1/S", Expect::NoArrival),
                ("m1/S", "m1/Y", Expect::NoArrival),
            ],
        },
        Case {
            name: "STA-REQ-0914 latch D -> Q tag map with a shift",
            netlist: LATCH,
            sdc: latch_fall_sdc(),
            delays: LATCH_DELAYS,
            rows: vec![("l1/D", "l1/Q", timed(7.625, 1.0 - 7.625 / 10.0))],
        },
        Case {
            name: "STA-REQ-0913 disabled arc",
            netlist: CHAIN,
            sdc: format!("{CHAIN_SDC}set_disable_timing -from A -to Y [get_cells u1]\n"),
            delays: CHAIN_DELAYS,
            rows: vec![
                ("a", "u1/A", Expect::Unconstrained),
                (
                    "u1/A",
                    "u1/Y",
                    Expect::Disabled(DisableReason::UserDisabled),
                ),
                ("u1/Y", "u2/A", Expect::NoArrival),
                ("u2/A", "u2/Y", Expect::NoArrival),
                ("u2/Y", "y", Expect::NoArrival),
            ],
        },
    ]
}

fn lib() -> Library {
    read_text(&library(Variant::Wt15), Variant::Wt15.name()).expect("fixture library")
}

fn session(netlist: &str, sdc: &str) -> TimingSession {
    let netlist = read_structural_netlist("arcs.v", netlist, &[lib()]).expect("netlist");
    TimingSession::new(netlist, vec![lib()], sdc, AnalysisOptions::default()).expect("session")
}

fn key(s: &TimingSession, name: &str) -> SessionNodeKey {
    s.key_of_name(name)
        .unwrap_or_else(|| panic!("no node {name}"))
}

fn annotations(s: &TimingSession, arcs: &[Arc]) -> DelayAnnotations<SessionNodeKey> {
    let mut out = DelayAnnotations::new();
    for &(from, to, early, late) in arcs {
        let delays = ArcDelays::uniform(early, late).expect("finite");
        out.insert(key(s, from), key(s, to), delays);
    }
    out
}

fn annotated(netlist: &str, sdc: &str, arcs: &[Arc]) -> TimingSession {
    let mut s = session(netlist, sdc);
    s.set_delay_annotations("default", annotations(&s, arcs))
        .expect("annotations");
    s
}

fn row_index(s: &TimingSession, table: &ArcTimingTable, from: &str, to: &str) -> usize {
    let (from, to) = (key(s, from), key(s, to));
    let found: Vec<usize> = table
        .rows()
        .iter()
        .enumerate()
        .filter(|(_, r)| r.from_key == from && r.to_key == to)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(found.len(), 1, "one row from {from:?} to {to:?}");
    found[0]
}

fn clock(s: &TimingSession, name: &str) -> ClockId {
    s.state()
        .constraints
        .clock_by_name(name)
        .unwrap_or_else(|| panic!("no clock {name}"))
        .id
}

fn assert_row(what: &str, row: &ArcTimingRow, expect: Expect) {
    match (expect, &row.timing) {
        (
            Expect::Timed {
                setup,
                criticality,
                hold,
            },
            ArcTiming::Propagated {
                setup: Some(got),
                hold_slack_ns,
            },
        ) => {
            assert_eq!(got.slack_ns, setup, "{what}: setup slack");
            assert_eq!(got.criticality.value(), criticality, "{what}: criticality");
            if let Some(hold) = hold {
                assert_eq!(*hold_slack_ns, Some(hold), "{what}: hold slack");
            }
        }
        (
            Expect::Unconstrained,
            ArcTiming::Propagated {
                setup: None,
                hold_slack_ns: None,
            },
        )
        | (Expect::NoArrival, ArcTiming::NoArrival) => {}
        (Expect::Disabled(reason), ArcTiming::Disabled(got)) => {
            assert_eq!(*got, reason, "{what}: disable reason");
        }
        (expect, got) => panic!("{what}: expected {expect:?}, got {got:?}"),
    }
}

#[test]
fn arc_slack_and_criticality_match_hand_computed_values() {
    for case in cases() {
        let s = annotated(case.netlist, &case.sdc, case.delays);
        let table = s.arc_timing("default").expect("arc timing");
        for (from, to, expect) in &case.rows {
            let i = row_index(&s, &table, from, to);
            let what = format!("{} {from} -> {to}", case.name);
            assert_row(&what, &table.rows()[i], *expect);
        }
    }
}

#[test]
fn rows_are_the_graph_arcs_in_index_order() {
    let s = annotated(CHAIN, CHAIN_SDC, CHAIN_DELAYS);
    let table = s.arc_timing("default").expect("STA-REQ-0912 arc timing");
    let arcs = s.graph().arcs();
    assert_eq!(table.rows().len(), arcs.len());
    for (row, arc) in table.rows().iter().zip(arcs) {
        assert_eq!((row.from, row.to, row.kind), (arc.src, arc.dst, arc.kind));
        assert_eq!(s.node_keys()[row.from.index()], row.from_key);
        assert_eq!(s.node_keys()[row.to.index()], row.to_key);
    }
}

#[test]
fn each_domain_pair_has_its_own_slack_and_criticality() {
    let s = annotated(CROSS, CROSS_SDC, CROSS_DELAYS);
    let table = s
        .arc_timing("default")
        .expect("STA-REQ-0914 STA-REQ-0915 STA-REQ-0916 arc timing");
    let (ca, cb) = (clock(&s, "ca"), clock(&s, "cb"));
    let pair = |launch: ClockId, capture: ClockId| {
        table
            .pairs()
            .iter()
            .position(|p| p.launch == launch && p.capture == capture)
            .unwrap_or_else(|| panic!("no pair {launch:?} -> {capture:?}"))
    };
    let (same, cross) = (pair(ca, ca), pair(ca, cb));
    assert_eq!(table.pairs().len(), 2);
    assert_eq!(table.pairs()[same].d_req_ns, 9.0);
    assert_eq!(table.pairs()[cross].d_req_ns, 1.5);
    let expected: [(&str, &str, Option<f64>, Option<f64>); 3] = [
        ("u1/A", "u1/Y", Some(7.875), Some(0.75)),
        ("u2/A", "u2/Y", Some(7.875), None),
        ("u3/A", "u3/Y", None, Some(0.75)),
    ];
    for (from, to, same_slack, cross_slack) in expected {
        let i = row_index(&s, &table, from, to);
        assert_eq!(table.pair_slack(i, same), same_slack, "{from} in (ca, ca)");
        assert_eq!(
            table.pair_slack(i, cross),
            cross_slack,
            "{from} in (ca, cb)"
        );
        let crit = |p| table.pair_criticality(i, p).map(|c| c.value());
        assert_eq!(crit(same), same_slack.map(|_| 0.125), "{from} in (ca, ca)");
        assert_eq!(crit(cross), cross_slack.map(|_| 0.5), "{from} in (ca, cb)");
    }
}

#[test]
fn criticality_is_one_when_the_pair_cannot_meet_its_check() {
    let sdc = CHAIN_SDC.replace("-max 2", "-max 12");
    let s = annotated(CHAIN, &sdc, CHAIN_DELAYS);
    let table = s.arc_timing("default").expect("STA-REQ-0916 arc timing");
    assert_eq!(table.pairs()[0].d_req_ns, -2.0);
    let i = row_index(&s, &table, "u1/A", "u1/Y");
    assert_row("D_req <= 0", &table.rows()[i], timed(-6.5, 1.0));
}

fn random_sessions() -> Vec<(String, TimingSession)> {
    let l = read_text(&library(Variant::Full), Variant::Full.name()).expect("library");
    let shape = Shape {
        inputs: 6,
        regs: 8,
        comb: 24,
        outputs: 6,
        clocks: 2,
        latches: 2,
    };
    (0..3u64)
        .map(|seed| {
            let netlist = build_netlist(&l, 0x0A4C_0000 + seed, &shape);
            let sdc = parse_sdc(&exception_sdc(&shape, &LibCatalog::from_library(&l)));
            let s =
                TimingSession::from_sdc(netlist, vec![l.clone()], sdc, AnalysisOptions::default())
                    .expect("session");
            (format!("random seed {seed}"), s)
        })
        .collect()
}

fn worst(slacks: [[f64; 2]; 2], an: An) -> f64 {
    slacks[Tr::Rise.index()][an.index()].min(slacks[Tr::Fall.index()][an.index()])
}

#[test]
fn the_worst_arc_slack_leaving_a_pin_is_its_pin_slack() {
    let mut sessions = random_sessions();
    for (name, sdc) in [
        ("latch", LATCH_SDC.to_owned()),
        ("latch from the falling edge", latch_fall_sdc()),
        (
            "latch under a propagated clock",
            format!("{LATCH_SDC}set_propagated_clock [get_clocks clk]\n"),
        ),
    ] {
        sessions.push((name.to_owned(), annotated(LATCH, &sdc, LATCH_DELAYS)));
    }
    for case in cases() {
        sessions.push((
            case.name.to_owned(),
            annotated(case.netlist, &case.sdc, case.delays),
        ));
    }
    for (what, s) in &sessions {
        let table = s.arc_timing("default").expect("STA-REQ-0914 arc timing");
        let backward = s.backward(0).expect("backward state");
        let corner = s.default_corner();
        let mut leaving: BTreeMap<NodeId, (f64, f64)> = BTreeMap::new();
        for row in table.rows() {
            let entry = leaving
                .entry(row.from)
                .or_insert((f64::INFINITY, f64::INFINITY));
            if let ArcTiming::Propagated {
                setup,
                hold_slack_ns,
            } = &row.timing
            {
                if let Some(setup) = setup {
                    entry.0 = entry.0.min(setup.slack_ns);
                }
                if let Some(hold) = hold_slack_ns {
                    entry.1 = entry.1.min(*hold);
                }
            }
        }
        for rec in &corner.endpoints.records {
            let entry = leaving
                .entry(rec.endpoint)
                .or_insert((f64::INFINITY, f64::INFINITY));
            match rec.kind.data_bound() {
                An::Late => entry.0 = entry.0.min(rec.slack),
                An::Early => entry.1 = entry.1.min(rec.slack),
            }
        }
        let mut compared = 0;
        for (node, (setup, hold)) in leaving {
            let pin = backward.pin_slack[node.index()];
            let name = s.node_name(node);
            assert_eq!(
                worst(pin, An::Late).to_bits(),
                setup.to_bits(),
                "{what} {name}: setup"
            );
            assert_eq!(
                worst(pin, An::Early).to_bits(),
                hold.to_bits(),
                "{what} {name}: hold"
            );
            compared += 1;
        }
        assert!(compared > 0, "{what}: no pin compared");
    }
}

#[test]
fn the_query_follows_delay_deltas_and_equals_the_full_analysis() {
    let mut fast = annotated(CHAIN, CHAIN_SDC, CHAIN_DELAYS);
    let mut full = fast.clone();
    let delta = annotations(&fast, &[("u2/A", "u2/Y", 0.75, 2.5)]);
    fast.merge_delay_annotations(&BTreeMap::from([("default".to_owned(), delta.clone())]))
        .expect("STA-REQ-0917 delta");
    let mut merged = full.delay_annotations("default").cloned().expect("set");
    for (&(from, to), &delays) in delta.iter() {
        merged.insert(from, to, delays);
    }
    full.set_delay_annotations("default", merged)
        .expect("full path");
    fast.verify_against_full().expect("bitwise equal");
    let (fast_t, full_t) = (
        fast.arc_timing("default").expect("fast"),
        full.arc_timing("default").expect("full"),
    );
    assert_eq!(format!("{fast_t:?}"), format!("{full_t:?}"));
    let i = row_index(&fast, &fast_t, "a", "u1/A");
    assert_row(
        "after the delta",
        &fast_t.rows()[i],
        Expect::Timed {
            setup: 2.5,
            criticality: 0.6875,
            hold: Some(2.75),
        },
    );
}

#[test]
fn an_unknown_corner_is_rejected() {
    let s = annotated(CHAIN, CHAIN_SDC, CHAIN_DELAYS);
    let err = s
        .arc_timing("slow")
        .expect_err("STA-REQ-0917 no corner slow");
    assert_eq!(err.code().as_deref(), Some("T0095"));
}
