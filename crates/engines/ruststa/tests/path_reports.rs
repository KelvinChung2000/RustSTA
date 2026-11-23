// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Worst paths per domain pair of a timing session against the annotated delays, the check
//! records, the pin slacks and the arc slacks (`STA-REQ-0918` to `STA-REQ-0921`).

mod support;

use std::collections::{BTreeMap, BTreeSet};

use rusteda_core::liberty::Library;
use rusteda_formats::liberty::read_text;
use ruststa::engine::analysis::AnalysisOptions;
use ruststa::engine::delay::annotate::{ArcDelays, DelayAnnotations};
use ruststa::engine::incr::{
    DomainPairPaths, PathStart, ReportedPath, SessionEdit, SessionNodeKey, TimingSession,
};
use ruststa::engine::store::layout::canon_f64;
use ruststa::engine::types::{An, NodeId, Tr};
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

const FLOP: &str = "module top(input clk, input a, output y);
  wire n1, q;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_dff_p r1(.CLK(clk), .D(n1), .Q(q));
  wt_buf_1 u2(.A(q), .Y(y));
endmodule";

const FLOP_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 0 -clock clk [get_ports a]
set_output_delay 0 -clock clk [get_ports y]
";

const FLOP_DELAYS: &[Arc] = &[
    ("a", "u1/A", 0.0625, 0.125),
    ("u1/A", "u1/Y", 0.125, 0.25),
    ("u1/Y", "r1/D", 0.0625, 0.125),
    ("r1/CLK", "r1/Q", 0.25, 0.375),
    ("r1/Q", "u2/A", 0.0625, 0.125),
    ("u2/A", "u2/Y", 0.125, 0.25),
    ("u2/Y", "y", 0.0625, 0.125),
];

const FLOP_CLOCKED_DELAYS: &[Arc] = &[
    ("clk", "r1/CLK", 0.125, 0.25),
    ("a", "u1/A", 0.0625, 0.125),
    ("u1/A", "u1/Y", 0.125, 0.25),
    ("u1/Y", "r1/D", 0.0625, 0.125),
    ("r1/CLK", "r1/Q", 0.25, 0.375),
    ("r1/Q", "u2/A", 0.0625, 0.125),
    ("u2/A", "u2/Y", 0.125, 0.25),
    ("u2/Y", "y", 0.0625, 0.125),
];

const LATCH_CLOCKED_DELAYS: &[Arc] = &[
    ("clk", "l1/G", 0.125, 0.25),
    ("a", "u1/A", 0.0625, 0.125),
    ("u1/A", "u1/Y", 0.125, 0.25),
    ("u1/Y", "l1/D", 0.0625, 0.125),
    ("l1/D", "l1/Q", 0.5, 0.75),
    ("l1/Q", "y", 0.0625, 0.125),
];

const DERATE: [f64; 2] = [0.75, 1.5];

type Arc = (&'static str, &'static str, f64, f64);

#[derive(Debug, Clone, Copy)]
struct Fixture {
    name: &'static str,
    netlist: &'static str,
    sdc: &'static str,
    delays: &'static [Arc],
    propagated: bool,
}

const fn fixture(
    name: &'static str,
    netlist: &'static str,
    sdc: &'static str,
    delays: &'static [Arc],
) -> Fixture {
    Fixture {
        name,
        netlist,
        sdc,
        delays,
        propagated: false,
    }
}

const FIXTURES: &[Fixture] = &[
    fixture("chain", CHAIN, CHAIN_SDC, CHAIN_DELAYS),
    fixture("two capture clocks", CROSS, CROSS_SDC, CROSS_DELAYS),
    fixture("multicycle and false path", EXC, EXC_SDC, EXC_DELAYS),
    fixture(
        "reconvergent",
        RECONVERGENT,
        RECONVERGENT_SDC,
        RECONVERGENT_DELAYS,
    ),
    fixture("latch", LATCH, LATCH_SDC, LATCH_DELAYS),
    fixture("flop", FLOP, FLOP_SDC, FLOP_DELAYS),
    Fixture {
        propagated: true,
        ..fixture(
            "flop under a propagated clock",
            FLOP,
            FLOP_SDC,
            FLOP_CLOCKED_DELAYS,
        )
    },
    Fixture {
        propagated: true,
        ..fixture(
            "latch under a propagated clock",
            LATCH,
            LATCH_SDC,
            LATCH_CLOCKED_DELAYS,
        )
    },
    fixture(
        "latch from the falling edge",
        LATCH,
        LATCH_FALL_SDC,
        LATCH_DELAYS,
    ),
];

impl Fixture {
    fn sdc(self, derate: Option<[f64; 2]>) -> String {
        let mut text = self.sdc.to_owned();
        if self.propagated {
            text.push_str("set_propagated_clock [get_clocks clk]\n");
        }
        if let Some([early, late]) = derate {
            text.push_str(&format!(
                "set_timing_derate -early {early}\nset_timing_derate -late {late}\n"
            ));
        }
        text
    }

    fn session(self, derate: Option<[f64; 2]>) -> TimingSession {
        let mut s = session(self.netlist, &self.sdc(derate));
        s.set_delay_annotations("default", annotations(&s, self.delays))
            .expect("annotations");
        s
    }
}

const LATCH_FALL_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 6 -clock clk -clock_fall [get_ports a]
set_output_delay 0 -clock clk [get_ports y]
";

fn lib() -> Library {
    read_text(&library(Variant::Wt15), Variant::Wt15.name()).expect("fixture library")
}

fn session(netlist: &str, sdc: &str) -> TimingSession {
    let netlist = read_structural_netlist("paths.v", netlist, &[lib()]).expect("netlist");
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

#[derive(Debug, Clone, Copy, PartialEq)]
enum Exactness {
    Bitwise,
    Within(f64),
}

impl Exactness {
    fn assert_eq(self, what: &str, got: f64, want: f64) {
        match self {
            Exactness::Bitwise => assert_eq!(got.to_bits(), want.to_bits(), "{what}"),
            Exactness::Within(tol) => assert!((got - want).abs() <= tol, "{what}: {got} vs {want}"),
        }
    }
}

fn fixture_sessions() -> Vec<(String, TimingSession, Exactness)> {
    let mut out = Vec::new();
    for f in FIXTURES.iter().copied() {
        for derate in [None, Some(DERATE)] {
            let name = format!("{} derate {derate:?}", f.name);
            out.push((name, f.session(derate), Exactness::Bitwise));
        }
    }
    for (name, s) in random_sessions() {
        out.push((name, s, Exactness::Within(1e-9)));
    }
    out
}

fn paths(s: &TimingSession, bound: An, n: usize) -> Vec<DomainPairPaths> {
    s.worst_paths("default", bound, n)
        .expect("STA-REQ-0920 worst paths")
}

fn worst_pin_slack(s: &TimingSession, node: NodeId, bound: An) -> f64 {
    let b = s.backward(0).expect("backward state");
    let pin = b.pin_slack[node.index()];
    pin[Tr::Rise.index()][bound.index()].min(pin[Tr::Fall.index()][bound.index()])
}

fn after_last_clamp(path: &ReportedPath) -> usize {
    let mut from = 0;
    let mut src = path.start.arrival_ns;
    for (i, step) in path.steps.iter().enumerate() {
        if step.entry_ns.to_bits() != canon_f64(src + step.shift_ns).to_bits() {
            from = i + 1;
        }
        src = step.pin.arrival_ns;
    }
    from
}

#[test]
fn the_worst_path_slack_is_the_pin_slack_and_the_arc_slack() {
    for (what, s, exact) in fixture_sessions() {
        let table = s.arc_timing("default").expect("STA-REQ-0914 arc timing");
        let records = &s.default_corner().endpoints.records;
        let mut arcs_compared = 0;
        let mut pins_compared = 0;
        for bound in An::ALL {
            for pair in paths(&s, bound, usize::MAX) {
                for path in &pair.paths {
                    let end = path.record.endpoint;
                    let worst_record = records
                        .iter()
                        .filter(|r| r.endpoint == end && r.kind.data_bound() == bound)
                        .map(|r| r.slack)
                        .reduce(f64::min)
                        .expect("a record");
                    if path.record.slack == worst_record {
                        exact.assert_eq(
                            &format!(
                                "{what} {bound:?} {}: STA-REQ-0919 pin slack",
                                s.node_name(end)
                            ),
                            worst_pin_slack(&s, end, bound),
                            path.record.slack,
                        );
                        pins_compared += 1;
                    }
                }
                let (Some(first), An::Late) = (pair.paths.first(), bound) else {
                    continue;
                };
                let slot = table
                    .pairs()
                    .iter()
                    .position(|p| p.launch == pair.launch && p.capture == pair.capture)
                    .expect("STA-REQ-0915 the pair has setup checks");
                for step in &first.steps[after_last_clamp(first)..] {
                    let arc_slack = table
                        .pair_slack(step.arc, slot)
                        .expect("STA-REQ-0914 an arc of a constrained path has a slack");
                    exact.assert_eq(
                        &format!("{what} arc {}: STA-REQ-0919 arc slack", step.arc),
                        arc_slack,
                        first.record.slack,
                    );
                    arcs_compared += 1;
                }
            }
        }
        assert!(pins_compared > 0, "{what}: no pin compared");
        assert!(arcs_compared > 0, "{what}: no arc compared");
    }
}

#[test]
fn steps_carry_the_annotated_delays_times_the_derate() {
    for f in FIXTURES.iter().copied() {
        for derate in [[1.0, 1.0], DERATE] {
            let s = f.session(Some(derate));
            let annotated: BTreeMap<(String, String), [f64; 2]> = f
                .delays
                .iter()
                .map(|&(from, to, early, late)| ((from.to_owned(), to.to_owned()), [early, late]))
                .collect();
            let mut compared = 0;
            for bound in An::ALL {
                let factor = derate[bound.index()];
                for path in paths(&s, bound, usize::MAX).iter().flat_map(|p| &p.paths) {
                    let mut src = path.start.node;
                    if let PathStart::Launch {
                        clock_pin,
                        delay_ns,
                        ..
                    } = path.launch
                        && let Some(delays) =
                            annotated.get(&(s.node_name(clock_pin), s.node_name(src)))
                    {
                        let exact = if f.propagated {
                            Exactness::Within(1e-12)
                        } else {
                            Exactness::Bitwise
                        };
                        exact.assert_eq(
                            &format!("{} {bound:?} launch: STA-REQ-0918", f.name),
                            delay_ns,
                            delays[bound.index()] * factor,
                        );
                        compared += 1;
                    }
                    for step in &path.steps {
                        let arc = (s.node_name(src), s.node_name(step.pin.node));
                        let want = annotated[&arc][bound.index()] * factor;
                        assert_eq!(
                            step.delay_ns.to_bits(),
                            want.to_bits(),
                            "{} {bound:?} {arc:?}: STA-REQ-0918",
                            f.name
                        );
                        compared += 1;
                        src = step.pin.node;
                    }
                }
            }
            assert!(compared > 0, "{}: no delay compared", f.name);
        }
    }
}

#[test]
fn steps_chain_the_propagated_arrivals_from_the_record_back_to_the_start() {
    let mut launches = 0;
    for (what, s, _) in fixture_sessions() {
        let corner = s.default_corner();
        let graph = s.graph();
        for bound in An::ALL {
            for path in paths(&s, bound, usize::MAX).iter().flat_map(|p| &p.paths) {
                let pins: Vec<_> = std::iter::once(&path.start)
                    .chain(path.steps.iter().map(|st| &st.pin))
                    .collect();
                for pin in &pins {
                    assert_eq!(
                        pin.arrival_ns.to_bits(),
                        corner.arrival(pin.node, pin.tag, pin.tr, bound).to_bits(),
                        "{what}: STA-REQ-0919 propagated arrival at {}",
                        s.node_name(pin.node)
                    );
                    assert_eq!(
                        pin.key,
                        s.node_keys()[pin.node.index()],
                        "{what}: STA-REQ-0921"
                    );
                }
                for (step, src) in path.steps.iter().zip(&pins) {
                    let arc = &graph.arcs()[step.arc];
                    assert_eq!(
                        (arc.src, arc.dst),
                        (src.node, step.pin.node),
                        "{what}: STA-REQ-0921 graph arc"
                    );
                    assert_eq!(
                        step.pin.arrival_ns.to_bits(),
                        canon_f64(step.entry_ns + step.delay_ns).to_bits(),
                        "{what}: STA-REQ-0919 entry plus delay"
                    );
                    assert!(
                        step.entry_ns <= canon_f64(src.arrival_ns + step.shift_ns),
                        "{what}: STA-REQ-0919 entry after the shift and clamp"
                    );
                }
                let last = pins.last().expect("a pin");
                assert_eq!(
                    (last.node, last.tag, last.tr),
                    (path.record.endpoint, path.record.tag, path.record.data_tr),
                    "{what}: STA-REQ-0921 the path ends at its record"
                );
                assert_eq!(
                    last.arrival_ns.to_bits(),
                    path.record.arrival.to_bits(),
                    "{what}: STA-REQ-0919 record arrival"
                );
                match path.launch {
                    PathStart::Seed => {}
                    PathStart::Launch {
                        clock_pin,
                        clock_arrival_ns,
                        delay_ns,
                    } => {
                        assert!(
                            graph.launches().iter().enumerate().any(|(i, l)| {
                                (l.out_pin, l.clock_pin) == (path.start.node, clock_pin)
                                    && !graph.is_launch_disabled(i)
                            }),
                            "{what}: STA-REQ-0921 an enabled launch from the clock pin"
                        );
                        assert_eq!(
                            delay_ns.to_bits(),
                            canon_f64(path.start.arrival_ns - clock_arrival_ns).to_bits(),
                            "{what}: STA-REQ-0918 launch delay"
                        );
                        launches += 1;
                    }
                }
            }
        }
    }
    assert!(launches > 0, "no launch traced");
}

const TIE_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 0 -clock clk [get_ports {a b c}]
set_output_delay -max 1 -clock clk [get_ports {ya yb yc}]
";

struct HandCase {
    fixture: Fixture,
    records: &'static [(&'static str, f64, f64, f64)],
    steps: &'static [(&'static str, &'static str, f64, f64, f64)],
}

fn hand_cases() -> [HandCase; 3] {
    [
        HandCase {
            fixture: fixture("multicycle and false path", EXC, EXC_SDC, EXC_DELAYS),
            records: &[("yc", 2.0, 9.0, 7.0), ("ya", 2.0, 19.0, 17.0)],
            steps: &[("ya", "u1/Y", 0.0, 0.5, 1.0)],
        },
        HandCase {
            fixture: fixture("equal slacks", EXC, TIE_SDC, EXC_DELAYS),
            records: &[
                ("ya", 2.0, 9.0, 7.0),
                ("yb", 2.0, 9.0, 7.0),
                ("yc", 2.0, 9.0, 7.0),
            ],
            steps: &[],
        },
        HandCase {
            fixture: fixture(
                "latch from the falling edge",
                LATCH,
                LATCH_FALL_SDC,
                LATCH_DELAYS,
            ),
            records: &[("l1/D", 6.5, 6.5, 0.0), ("y", 2.375, 10.0, 7.625)],
            steps: &[
                ("y", "l1/D", 0.0, 6.375, 0.125),
                ("y", "l1/Q", -5.0, 1.5, 0.75),
                ("y", "y", 0.0, 2.25, 0.125),
            ],
        },
    ]
}

#[test]
fn reported_paths_match_hand_computed_values() {
    for case in hand_cases() {
        let what = case.fixture.name;
        let s = case.fixture.session(None);
        let pairs = paths(&s, An::Late, usize::MAX);
        assert_eq!(pairs.len(), 1, "{what}: STA-REQ-0920 one domain pair");
        let got: Vec<(String, f64, f64, f64)> = pairs[0]
            .paths
            .iter()
            .map(|p| {
                let r = &p.record;
                (s.node_name(r.endpoint), r.arrival, r.required, r.slack)
            })
            .collect();
        let want: Vec<(String, f64, f64, f64)> = case
            .records
            .iter()
            .map(|&(end, a, r, sl)| (end.to_owned(), a, r, sl))
            .collect();
        assert_eq!(got, want, "{what}: STA-REQ-0919 STA-REQ-0920");
        for &(end, sink, shift, entry, delay) in case.steps {
            let path = pairs[0]
                .paths
                .iter()
                .find(|p| s.node_name(p.record.endpoint) == end)
                .expect("a path into the endpoint");
            let step = path
                .steps
                .iter()
                .find(|st| s.node_name(st.pin.node) == sink)
                .expect("a step into the sink");
            assert_eq!(
                (step.shift_ns, step.entry_ns, step.delay_ns),
                (shift, entry, delay),
                "{what} {end} {sink}: STA-REQ-0919 shift, entry and delay"
            );
        }
    }
}

#[test]
fn each_pair_ranks_one_path_per_endpoint_by_slack() {
    for (what, s, _) in fixture_sessions() {
        let records = &s.default_corner().endpoints.records;
        for bound in An::ALL {
            let family: BTreeSet<_> = records
                .iter()
                .filter(|r| r.kind.data_bound() == bound)
                .map(|r| (r.launch_clock, r.capture_clock))
                .collect();
            for n in [0, 1, 2, usize::MAX] {
                let pairs = paths(&s, bound, n);
                let order: Vec<_> = pairs.iter().map(|p| (p.launch, p.capture)).collect();
                assert_eq!(
                    order,
                    family.iter().copied().collect::<Vec<_>>(),
                    "{what} {bound:?}: STA-REQ-0920 pairs"
                );
                for pair in &pairs {
                    let in_pair: Vec<_> = records
                        .iter()
                        .filter(|r| {
                            r.kind.data_bound() == bound
                                && (r.launch_clock, r.capture_clock) == (pair.launch, pair.capture)
                        })
                        .collect();
                    let endpoints: BTreeSet<NodeId> = in_pair.iter().map(|r| r.endpoint).collect();
                    assert_eq!(
                        pair.paths.len(),
                        endpoints.len().min(n),
                        "{what} {bound:?} n {n}: STA-REQ-0920 count"
                    );
                    let mut seen = BTreeSet::new();
                    for w in pair.paths.windows(2) {
                        let key = |p: &ReportedPath| {
                            (p.record.endpoint, p.record.data_tr.index(), p.record.tag)
                        };
                        assert!(
                            w[0].record.slack < w[1].record.slack
                                || (w[0].record.slack == w[1].record.slack
                                    && key(&w[0]) < key(&w[1])),
                            "{what} {bound:?}: STA-REQ-0920 order"
                        );
                    }
                    for path in &pair.paths {
                        assert!(
                            seen.insert(path.record.endpoint),
                            "{what}: STA-REQ-0920 one path per endpoint"
                        );
                        let worst = in_pair
                            .iter()
                            .filter(|r| r.endpoint == path.record.endpoint)
                            .map(|r| r.slack)
                            .reduce(f64::min)
                            .expect("a record");
                        assert_eq!(
                            path.record.slack.to_bits(),
                            worst.to_bits(),
                            "{what}: STA-REQ-0920 the endpoint's worst record"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn the_report_follows_delay_deltas_and_netlist_edits() {
    let base = fixture("chain", CHAIN, CHAIN_SDC, CHAIN_DELAYS);
    let mut fast = base.session(None);
    let mut full = fast.clone();
    let delta = annotations(&fast, &[("u2/A", "u2/Y", 0.75, 2.5)]);
    fast.merge_delay_annotations(&BTreeMap::from([("default".to_owned(), delta.clone())]))
        .expect("delta");
    let mut merged = full.delay_annotations("default").cloned().expect("set");
    for (&(from, to), &delays) in delta.iter() {
        merged.insert(from, to, delays);
    }
    full.set_delay_annotations("default", merged)
        .expect("full path");
    let report = paths(&fast, An::Late, 1);
    assert_eq!(
        format!("{report:?}"),
        format!("{:?}", paths(&full, An::Late, 1)),
        "STA-REQ-0920 merge equals set"
    );
    let step = report[0].paths[0]
        .steps
        .iter()
        .find(|st| fast.node_name(st.pin.node) == "u2/Y")
        .expect("u2/Y on the path");
    assert_eq!(step.delay_ns, 2.5, "STA-REQ-0920 the new delay");

    let mut edited = session(CHAIN, CHAIN_SDC);
    let before = format!("{:?}", paths(&edited, An::Late, 1));
    let inst = edited.netlist().find_instance("u2").expect("u2");
    let faster = edited.ensure_cell("wt_buf_2").expect("wt_buf_2");
    edited
        .apply_edits(&[SessionEdit::SwapCell {
            inst,
            new_cell: faster,
        }])
        .expect("swap");
    let after = format!("{:?}", paths(&edited, An::Late, 1));
    assert_ne!(before, after, "STA-REQ-0920 the edit moves the path");
    let fresh = TimingSession::new(
        edited.netlist().clone(),
        vec![lib()],
        CHAIN_SDC,
        AnalysisOptions::default(),
    )
    .expect("fresh session");
    assert_eq!(
        after,
        format!("{:?}", paths(&fresh, An::Late, 1)),
        "STA-REQ-0920 the edited session equals a fresh one"
    );
}

fn launch_arc(clock: &str, when: &str, delay: f64) -> String {
    let table = format!("(lut_2x2) {{ values (\"{delay}, {delay}\", \"{delay}, {delay}\"); }}");
    format!(
        "      timing () {{
        related_pin : \"{clock}\";
        timing_sense : non_unate;
        timing_type : rising_edge;
        {when}
        cell_rise {table}
        cell_fall {table}
        rise_transition {table}
        fall_transition {table}
      }}
"
    )
}

fn two_launch_cell(name: &str, clocks: &[&str], arcs: &[String]) -> String {
    let clock_pins: String = clocks
        .iter()
        .map(|c| {
            format!("    pin ({c}) {{ direction : input; clock : true; capacitance : 0.002; }}\n")
        })
        .collect();
    format!(
        "  cell ({name}) {{
    area : 5.0;
    ff (IQ, IQN) {{ clocked_on : \"{}\"; next_state : \"D\"; }}
{clock_pins}    pin (D) {{ direction : input; capacitance : 0.002; }}
    pin (Q) {{
      direction : output;
      capacitance : 0.002;
      function : \"IQ\";
{}    }}
  }}
",
        clocks[0],
        arcs.concat()
    )
}

#[test]
fn launches_from_one_clock_pin_start_a_path_and_from_two_are_ambiguous() {
    let cases = [
        (
            "wt_dff_when",
            "wt_dff_when r1(.CLK(clk), .D(a), .Q(y));",
            two_launch_cell(
                "wt_dff_when",
                &["CLK"],
                &[
                    launch_arc("CLK", "when : \"D\";", 0.125),
                    launch_arc("CLK", "when : \"!D\";", 0.25),
                ],
            ),
            None,
        ),
        (
            "wt_dff_two_clocks",
            "wt_dff_two_clocks r1(.CKA(clk), .CKB(clk), .D(a), .Q(y));",
            two_launch_cell(
                "wt_dff_two_clocks",
                &["CKA", "CKB"],
                &[launch_arc("CKA", "", 0.125), launch_arc("CKB", "", 0.25)],
            ),
            Some("T0096"),
        ),
    ];
    for (cell, instance, text, want_err) in cases {
        let base = library(Variant::Wt15);
        let end = base.rfind('}').expect("library group");
        let lib = read_text(&format!("{}{text}}}\n", &base[..end]), "wt15_launches")
            .expect("library with the cell");
        let netlist = format!("module top(input clk, input a, output y);\n  {instance}\nendmodule");
        let netlist =
            read_structural_netlist("launch.v", &netlist, std::slice::from_ref(&lib)).expect(cell);
        let s = TimingSession::new(netlist, vec![lib], FLOP_SDC, AnalysisOptions::default())
            .expect("session");
        let q = s.find_node("r1/Q").expect("r1/Q");
        let launches = s
            .graph()
            .launches()
            .iter()
            .filter(|l| l.out_pin == q)
            .count();
        assert_eq!(launches, 2, "{cell}: two launches into Q");
        match (s.worst_paths("default", An::Late, 1), want_err) {
            (Ok(pairs), None) => {
                let path = pairs
                    .iter()
                    .flat_map(|p| &p.paths)
                    .find(|p| p.start.node == q)
                    .expect("a path from Q");
                let PathStart::Launch { clock_pin, .. } = path.launch else {
                    panic!("{cell}: STA-REQ-0921 a launch start");
                };
                assert_eq!(s.node_name(clock_pin), "r1/CLK", "{cell}: STA-REQ-0921");
            }
            (Err(err), Some(code)) => {
                assert_eq!(err.code().as_deref(), Some(code), "{cell}: STA-REQ-0921");
            }
            (got, want) => panic!("{cell}: {got:?} where {want:?} was expected"),
        }
    }
}

#[test]
fn an_unknown_corner_is_rejected() {
    let s = session(CHAIN, CHAIN_SDC);
    let err = s
        .worst_paths("slow", An::Late, 1)
        .expect_err("STA-REQ-0920 no corner slow");
    assert_eq!(err.code().as_deref(), Some("T0095"));
}
