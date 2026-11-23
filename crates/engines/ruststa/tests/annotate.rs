// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Annotated arc delays on the closed-form libraries of both default PDK conventions
//! (`STA-REQ-0900` to `STA-REQ-0906`).

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use rusteda_core::liberty::Library;
use rusteda_formats::liberty::read_text;
use ruststa::engine::analysis::AnalysisOptions;
use ruststa::engine::delay::annotate::{ArcDelays, DelayAnnotations};
use ruststa::engine::incr::{SessionError, SessionNodeKey, TimingSession};
use ruststa::engine::types::{An, NodeId, Tr};
use ruststa_fixtures::liberty::{Variant, library};
use support::legacy_import::read_structural_netlist;

const LIBRARIES: [Variant; 2] = [Variant::Wt15, Variant::GfConv];

const NETLIST: &str = "module top(input clk, input a, output y);
  wire n1, q;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_dff_p r1(.CLK(clk), .D(n1), .Q(q));
  wt_buf_1 u2(.A(q), .Y(y));
endmodule";

const PERIOD: f64 = 10.0;
const SETUP: f64 = 0.04;

const SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 0 -clock clk [get_ports a]
set_output_delay 0 -clock clk [get_ports y]
";

#[derive(Debug, Clone, Copy)]
struct Case {
    propagated: bool,
    derate: [f64; 2],
}

const IDEAL: Case = Case {
    propagated: false,
    derate: [1.0, 1.0],
};
const PROPAGATED: Case = Case {
    propagated: true,
    derate: [1.0, 1.0],
};
const DERATED: Case = Case {
    propagated: true,
    derate: [0.75, 1.25],
};

impl Case {
    fn sdc(self) -> String {
        let mut text = SDC.to_owned();
        if self.propagated {
            text.push_str("set_propagated_clock [get_clocks clk]\n");
        }
        if self.derate != [1.0, 1.0] {
            let [early, late] = self.derate;
            text.push_str(&format!(
                "set_timing_derate -early {early}\nset_timing_derate -late {late}\n"
            ));
        }
        text
    }

    fn factor(self, an: An) -> f64 {
        self.derate[an.index()]
    }
}

fn lib(variant: Variant) -> Library {
    read_text(&library(variant), variant.name()).expect("fixture library")
}

fn session(variant: Variant, case: Case, options: AnalysisOptions) -> TimingSession {
    session_of(variant, NETLIST, &case.sdc(), options)
}

fn session_of(
    variant: Variant,
    netlist: &str,
    sdc: &str,
    options: AnalysisOptions,
) -> TimingSession {
    let libs = vec![lib(variant)];
    let netlist = read_structural_netlist("annotate.v", netlist, &libs).expect("netlist");
    TimingSession::new(netlist, libs, sdc, options).expect("session")
}

fn key(s: &TimingSession, name: &str) -> SessionNodeKey {
    s.key_of_name(name)
        .unwrap_or_else(|| panic!("no node {name}"))
}

fn node(s: &TimingSession, name: &str) -> NodeId {
    s.find_node(name)
        .unwrap_or_else(|| panic!("no node {name}"))
}

fn arrival(s: &TimingSession, name: &str, tr: Tr, an: An) -> f64 {
    s.default_corner()
        .worst_arrival(node(s, name), tr, an)
        .unwrap_or_else(|| panic!("no arrival at {name}"))
        .1
}

const ARCS: [(&str, &str, f64, f64); 8] = [
    ("clk", "r1/CLK", 0.015625, 0.03125),
    ("a", "u1/A", 0.0625, 0.125),
    ("u1/A", "u1/Y", 0.125, 0.25),
    ("u1/Y", "r1/D", 0.03125, 0.0625),
    ("r1/CLK", "r1/Q", 0.25, 0.5),
    ("r1/Q", "u2/A", 0.0625, 0.125),
    ("u2/A", "u2/Y", 0.125, 0.25),
    ("u2/Y", "y", 0.03125, 0.0625),
];

fn annotations(
    s: &TimingSession,
    arcs: &[(&str, &str, f64, f64)],
) -> DelayAnnotations<SessionNodeKey> {
    let mut out = DelayAnnotations::new();
    for &(from, to, early, late) in arcs {
        let delays = ArcDelays::uniform(early, late).expect("finite");
        out.insert(key(s, from), key(s, to), delays);
    }
    out
}

fn delay(from: &str, to: &str, an: An) -> f64 {
    let &(_, _, early, late) = ARCS
        .iter()
        .find(|a| a.0 == from && a.1 == to)
        .expect("annotated arc");
    match an {
        An::Early => early,
        An::Late => late,
    }
}

fn path(arcs: &[(&str, &str)], an: An, factor: f64) -> f64 {
    arcs.iter()
        .map(|&(from, to)| delay(from, to, an) * factor)
        .sum()
}

fn assert_close(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "{what}: {actual} vs {expected}"
    );
}

#[test]
fn fully_annotated_arrivals_and_slacks_are_the_annotated_sums() {
    for variant in LIBRARIES {
        for case in [IDEAL, PROPAGATED, DERATED] {
            let what = format!(
                "STA-REQ-0900 STA-REQ-0901 STA-REQ-0902 {} {case:?}",
                variant.name()
            );
            let mut s = session(variant, case, AnalysisOptions::default());
            s.set_delay_annotations("default", annotations(&s, &ARCS))
                .expect("annotated");
            let latency = |an: An| match case.propagated {
                true => delay("clk", "r1/CLK", an) * case.factor(an),
                false => 0.0,
            };
            for an in An::ALL {
                let factor = case.factor(an);
                let to_d = path(
                    &[("a", "u1/A"), ("u1/A", "u1/Y"), ("u1/Y", "r1/D")],
                    an,
                    factor,
                );
                let launch = [
                    ("r1/CLK", "r1/Q"),
                    ("r1/Q", "u2/A"),
                    ("u2/A", "u2/Y"),
                    ("u2/Y", "y"),
                ];
                let to_y = latency(an) + path(&launch, an, factor);
                for tr in Tr::ALL {
                    assert_close(arrival(&s, "r1/D", tr, an), to_d, &format!("{what} r1/D"));
                    assert_close(arrival(&s, "y", tr, an), to_y, &format!("{what} y"));
                }
            }
            let late_d = arrival(&s, "r1/D", Tr::Rise, An::Late);
            let late_y = arrival(&s, "y", Tr::Rise, An::Late);
            for tr in Tr::ALL {
                assert_close(
                    s.pin_slack(node(&s, "y"), tr, An::Late),
                    PERIOD - late_y,
                    &format!("{what} y slack"),
                );
                for name in ["a", "u1/Y", "r1/D"] {
                    assert_close(
                        s.pin_slack(node(&s, name), tr, An::Late),
                        PERIOD + latency(An::Early) - SETUP - late_d,
                        &format!("{what} {name} slack"),
                    );
                }
            }
            s.verify_against_full().expect("STA-REQ-0906");
        }
    }
}

#[test]
fn partial_annotation_keeps_every_other_delay_and_every_transition() {
    for variant in LIBRARIES {
        let plain = session(variant, IDEAL, AnalysisOptions::default());
        let mut s = plain.clone();
        s.set_delay_annotations("default", annotations(&s, &[("u1/A", "u1/Y", 0.375, 0.75)]))
            .expect("annotated");
        let what = format!("STA-REQ-0903 STA-REQ-0904 {}", variant.name());
        for n in 0..s.graph().num_nodes() {
            let n = NodeId(n as u32);
            for tr in Tr::ALL {
                for an in An::ALL {
                    assert_eq!(
                        s.pin_slew(n, tr, an).to_bits(),
                        plain.pin_slew(n, tr, an).to_bits(),
                        "{what}: transition of {}",
                        s.node_name(n)
                    );
                }
            }
        }
        for an in An::ALL {
            for tr in Tr::ALL {
                for name in ["u1/A", "r1/Q", "u2/A", "u2/Y", "y"] {
                    assert_eq!(
                        arrival(&s, name, tr, an).to_bits(),
                        arrival(&plain, name, tr, an).to_bits(),
                        "{what}: arrival at {name}"
                    );
                }
                let annotated = match an {
                    An::Early => 0.375,
                    An::Late => 0.75,
                };
                assert_eq!(
                    arrival(&s, "r1/D", tr, an),
                    arrival(&plain, "u1/A", tr, an) + annotated,
                    "{what}: arrival at r1/D"
                );
            }
        }
        s.verify_against_full().expect("STA-REQ-0906");
    }
}

#[test]
fn annotations_naming_no_arc_or_corner_are_errors() {
    for variant in LIBRARIES {
        let mut s = session(variant, IDEAL, AnalysisOptions::default());
        let before = arrival(&s, "y", Tr::Rise, An::Late);
        for (corner, from, to, code) in [
            ("default", "a", "y", "T0091"),
            ("default", "r1/CLK", "r1/D", "T0091"),
            ("default", "u1/Y", "u1/A", "T0091"),
            ("slow", "u1/A", "u1/Y", "T0092"),
        ] {
            let err = s
                .set_delay_annotations(corner, annotations(&s, &[(from, to, 0.1, 0.2)]))
                .expect_err("STA-REQ-0901 unknown arc or corner");
            assert_eq!(err.code().as_deref(), Some(code), "{from} -> {to}: {err}");
            assert!(s.delay_annotations(corner).is_none());
            assert_eq!(arrival(&s, "y", Tr::Rise, An::Late), before);
        }
        s.verify_against_full().expect("previous analysis stays");
    }
}

#[test]
fn node_keyed_annotations_match_session_keyed_ones() {
    for variant in LIBRARIES {
        let mut keyed = session(variant, PROPAGATED, AnalysisOptions::default());
        keyed
            .set_delay_annotations("default", annotations(&keyed, &ARCS))
            .expect("annotated");
        let mut by_node = DelayAnnotations::new();
        for &(from, to, early, late) in &ARCS {
            let delays = ArcDelays::uniform(early, late).expect("finite");
            by_node.insert(node(&keyed, from), node(&keyed, to), delays);
        }
        let options = AnalysisOptions {
            annotations: BTreeMap::from([("default".to_owned(), Arc::new(by_node))]),
            ..AnalysisOptions::default()
        };
        let direct = session(variant, PROPAGATED, options);
        assert_eq!(
            direct.delay_annotations("default"),
            keyed.delay_annotations("default")
        );
        for name in ["r1/D", "y"] {
            for an in An::ALL {
                assert_eq!(
                    arrival(&direct, name, Tr::Fall, an).to_bits(),
                    arrival(&keyed, name, Tr::Fall, an).to_bits(),
                    "STA-REQ-0905 {}: {name}",
                    variant.name()
                );
            }
        }
        direct.verify_against_full().expect("STA-REQ-0906");
    }
}

#[test]
fn incremental_equals_full_with_annotations() {
    for variant in LIBRARIES {
        for case in [IDEAL, PROPAGATED, DERATED] {
            let mut s = session(variant, case, AnalysisOptions::default());
            s.set_delay_annotations("default", annotations(&s, &ARCS))
                .expect("annotated");
            s.verify_against_full()
                .expect("STA-REQ-0906 after annotation");

            let doubled: Vec<_> = ARCS
                .iter()
                .map(|&(f, t, e, l)| (f, t, 2.0 * e, 2.0 * l))
                .collect();
            s.set_delay_annotations("default", annotations(&s, &doubled))
                .expect("re-annotated");
            s.verify_against_full().expect("after new values");

            let u2 = s.netlist().find_instance("u2").expect("u2");
            let buf2 = s.ensure_cell("wt_buf_2").expect("wt_buf_2");
            s.swap_cell(u2, buf2).expect("swap");
            s.verify_against_full().expect("after an edit");

            s.set_delay_annotations("default", DelayAnnotations::new())
                .expect("removed");
            assert!(s.delay_annotations("default").is_none());
            s.verify_against_full().expect("after removal");

            s.set_delay_annotations("default", annotations(&s, &ARCS))
                .expect("annotated again");
            let err: SessionError = s.remove_instance(u2).expect_err("STA-REQ-0905");
            assert_eq!(err.code().as_deref(), Some("T0093"), "{err}");
            let kept: Vec<_> = ARCS
                .iter()
                .copied()
                .filter(|&(f, t, _, _)| !f.starts_with("u2/") && !t.starts_with("u2/"))
                .collect();
            s.set_delay_annotations("default", annotations(&s, &kept))
                .expect("annotations without the removed pins");
            s.verify_against_full().expect("after recovery");
        }
    }
}

#[test]
fn unresolved_annotations_are_counted_and_named_in_key_order() {
    for variant in LIBRARIES {
        let mut s = session(variant, IDEAL, AnalysisOptions::default());
        let bad = [
            ("a", "y"),
            ("u1/Y", "u1/A"),
            ("r1/CLK", "r1/D"),
            ("u2/Y", "a"),
        ];
        let mut keyed: Vec<_> = bad
            .iter()
            .map(|&(from, to)| (node(&s, from), node(&s, to)))
            .collect();
        keyed.sort();
        let arcs: Vec<_> = bad.iter().map(|&(f, t)| (f, t, 0.1, 0.2)).collect();
        let err = s
            .set_delay_annotations("default", annotations(&s, &arcs))
            .expect_err("STA-REQ-0901");
        let text = err.to_string();
        assert!(text.contains("4 delay annotations"), "{text}");
        let named: Vec<String> = keyed
            .iter()
            .take(3)
            .map(|(from, to)| format!("node {} -> node {}", from.0, to.0))
            .collect();
        assert!(text.contains(&named.join(", ")), "{text}");
        let (from, to) = keyed[3];
        assert!(
            !text.contains(&format!("node {} -> node {}", from.0, to.0)),
            "{text}"
        );
    }
}

fn distinct_delays() -> [[[f64; 2]; 2]; 2] {
    let mut d = [[[0.0; 2]; 2]; 2];
    for ti in Tr::ALL {
        for to in Tr::ALL {
            for an in An::ALL {
                d[ti.index()][to.index()][an.index()] =
                    0.125 * (1 + ti.index() * 4 + to.index() * 2 + an.index()) as f64;
            }
        }
    }
    d
}

#[test]
fn per_transition_delays_follow_the_timing_sense() {
    for variant in LIBRARIES {
        for (cell, inverting) in [("wt_buf_1", false), ("wt_inv_1", true)] {
            let netlist = format!(
                "module top(input clk, input a, output y);
  wire n1;
  {cell} u1(.A(a), .Y(n1));
  wt_dff_p r1(.CLK(clk), .D(n1), .Q(y));
endmodule"
            );
            let mut s = session_of(variant, &netlist, SDC, AnalysisOptions::default());
            let d = distinct_delays();
            let mut set = DelayAnnotations::new();
            set.insert(
                key(&s, "u1/A"),
                key(&s, "u1/Y"),
                ArcDelays::new(d).expect("finite"),
            );
            set.insert(
                key(&s, "r1/CLK"),
                key(&s, "r1/Q"),
                ArcDelays::new(d).expect("finite"),
            );
            s.set_delay_annotations("default", set).expect("annotated");
            for to in Tr::ALL {
                let ti = match inverting {
                    true => to.opposite(),
                    false => to,
                };
                for an in An::ALL {
                    assert_eq!(
                        arrival(&s, "u1/Y", to, an),
                        arrival(&s, "u1/A", ti, an) + d[ti.index()][to.index()][an.index()],
                        "STA-REQ-0900 STA-REQ-0902 {} {cell}: {to:?} {an:?}",
                        variant.name()
                    );
                    assert_eq!(
                        arrival(&s, "r1/Q", to, an),
                        d[Tr::Rise.index()][to.index()][an.index()],
                        "STA-REQ-0900 STA-REQ-0902 {} launch: {to:?} {an:?}",
                        variant.name()
                    );
                }
            }
            s.verify_against_full().expect("STA-REQ-0906");
        }
    }
}

const LATCH: &str = "module top(input clk, input a, input en, output y, output z);
  wt_dlatch_p l1(.G(clk), .D(a), .Q(y));
  wt_tbuf_1 t1(.A(a), .OE(en), .Y(z));
endmodule";

const LATCH_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 6 -clock clk [get_ports a]
set_input_delay 0 -clock clk [get_ports en]
set_output_delay 0 -clock clk [get_ports {y z}]
";

#[test]
fn latch_and_three_state_arcs_take_their_annotation() {
    for variant in LIBRARIES {
        let plain = session_of(variant, LATCH, LATCH_SDC, AnalysisOptions::default());
        for (from, to) in [
            ("l1/D", "l1/Q"),
            ("l1/G", "l1/Q"),
            ("t1/A", "t1/Y"),
            ("t1/OE", "t1/Y"),
        ] {
            let what = format!(
                "STA-REQ-0901 STA-REQ-0902 STA-REQ-0903 {} {from} -> {to}",
                variant.name()
            );
            let mut s = plain.clone();
            s.set_delay_annotations("default", annotations(&s, &[(from, to, 7.5, 8.0)]))
                .expect(&what);
            assert_ne!(
                s.default_corner()
                    .worst_arrival(node(&s, to), Tr::Rise, An::Late),
                plain
                    .default_corner()
                    .worst_arrival(node(&plain, to), Tr::Rise, An::Late),
                "{what}: arrival"
            );
            for n in 0..s.graph().num_nodes() {
                let n = NodeId(n as u32);
                for tr in Tr::ALL {
                    for an in An::ALL {
                        assert_eq!(
                            s.pin_slew(n, tr, an).to_bits(),
                            plain.pin_slew(n, tr, an).to_bits(),
                            "{what}: transition of {}",
                            s.node_name(n)
                        );
                    }
                }
            }
            s.verify_against_full().expect(&what);
        }
    }
}

#[test]
fn annotations_on_disabled_arcs_are_accepted_and_carry_no_arrival() {
    for variant in LIBRARIES {
        for (disable, from, to, probe) in [
            ("-from A -to Y [get_cells u1]", "u1/A", "u1/Y", "r1/D"),
            ("-from CLK -to Q [get_cells r1]", "r1/CLK", "r1/Q", "y"),
        ] {
            let sdc = format!("{SDC}set_disable_timing {disable}\n");
            let what = format!("STA-REQ-0901 {} {from} -> {to}", variant.name());
            let mut s = session_of(variant, NETLIST, &sdc, AnalysisOptions::default());
            s.set_delay_annotations("default", annotations(&s, &[(from, to, 0.5, 1.0)]))
                .expect(&what);
            for tr in Tr::ALL {
                for an in An::ALL {
                    assert_eq!(
                        s.default_corner().worst_arrival(node(&s, probe), tr, an),
                        None,
                        "{what}: arrival at {probe}"
                    );
                }
            }
            s.verify_against_full().expect(&what);
        }
    }
}

const RECONVERGENT: &str = "module top(input clk, input a, input sel, output y);
  wire n1, m;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_mux2_1 m1(.A(n1), .B(a), .S(sel), .Y(m));
  wt_dff_p r1(.CLK(clk), .D(m), .Q(y));
endmodule";

#[test]
fn incremental_equals_full_when_only_required_times_move() {
    let sdc = format!("{SDC}set_input_delay 0 -clock clk [get_ports sel]\n");
    for variant in LIBRARIES {
        let mut s = session_of(variant, RECONVERGENT, &sdc, AnalysisOptions::default());
        let mut endpoint_late = None;
        for (early, late) in [(0.0625, 0.125), (0.03125, 0.0625), (0.125, 0.25)] {
            s.set_delay_annotations(
                "default",
                annotations(
                    &s,
                    &[("m1/B", "m1/Y", early, late), ("u1/A", "u1/Y", 1.0, 2.0)],
                ),
            )
            .expect("annotated");
            let late_at_d = arrival(&s, "r1/D", Tr::Rise, An::Late).to_bits();
            assert_eq!(*endpoint_late.get_or_insert(late_at_d), late_at_d);
            s.verify_against_full().unwrap_or_else(|e| {
                panic!("STA-REQ-0906 {} B->Y {early}/{late}: {e:?}", variant.name())
            });
        }
    }
}
