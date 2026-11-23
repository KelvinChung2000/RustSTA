// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Delay deltas of a timing session against the full path of `set_delay_annotations` and the full
//! analysis, bit for bit after every step (`STA-REQ-0907` to `STA-REQ-0911`), with the arc timing
//! of every step (`STA-REQ-0917`).

mod support;

use std::collections::BTreeMap;

use rusteda_core::liberty::Library;
use rusteda_formats::liberty::read_text;
use ruststa::engine::analysis::AnalysisOptions;
use ruststa::engine::delay::annotate::{ArcDelays, DelayAnnotations};
use ruststa::engine::incr::{SessionNodeKey, TimingSession};
use ruststa_fixtures::liberty::{Variant, library};
use support::legacy_import::read_structural_netlist;

const LIBRARIES: [Variant; 2] = [Variant::Wt15, Variant::GfConv];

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

const LATCH: &str = "module top(input clk, input a, output y);
  wire n1;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_dlatch_p l1(.G(clk), .D(n1), .Q(y));
endmodule";

const LATCH_SDC: &str = "create_clock -name clk -period 10 [get_ports clk]
set_input_delay 6 -clock clk [get_ports a]
set_output_delay 0 -clock clk [get_ports y]
";

const RECONVERGENT: &str = "module top(input clk, input a, input sel, output y);
  wire n1, m;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_mux2_1 m1(.A(n1), .B(a), .S(sel), .Y(m));
  wt_dff_p r1(.CLK(clk), .D(m), .Q(y));
endmodule";

const FLOATING: &str = "module top(input clk, input a, output y);
  wire n1, m, fl;
  wt_buf_1 u1(.A(a), .Y(n1));
  wt_mux2_1 m1(.A(n1), .B(a), .S(fl), .Y(m));
  wt_dff_p r1(.CLK(clk), .D(m), .Q(y));
endmodule";

const PROPAGATED: &str = "set_propagated_clock [get_clocks clk]\n";
const EXCEPTIONS: &str = "set_multicycle_path 2 -setup -from [get_ports a]\nset_false_path -from [get_clocks clk] -to [get_ports y]\n";
const DERATED: &str = "set_timing_derate -early 0.75\nset_timing_derate -late 1.25\n";

type Arc = (&'static str, &'static str, f64, f64);

#[derive(Debug)]
struct Case {
    name: &'static str,
    netlist: &'static str,
    sdc: String,
    initial: &'static [Arc],
    steps: &'static [&'static [Arc]],
    moves: bool,
}

fn cases() -> Vec<Case> {
    let flop = |extra: &str| format!("{FLOP_SDC}{extra}");
    vec![
        Case {
            name: "STA-REQ-0907 STA-REQ-0909 sequence of data arcs",
            netlist: FLOP,
            sdc: flop(""),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("u1/A", "u1/Y", 0.25, 0.5)],
                &[("u2/A", "u2/Y", 0.125, 0.25), ("a", "u1/A", 0.5, 1.0)],
                &[("u1/A", "u1/Y", 0.03125, 0.0625)],
                &[("u1/Y", "r1/D", 1.0, 2.0), ("u2/Y", "y", 0.0, 0.0)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0909 launch arc",
            netlist: FLOP,
            sdc: flop(""),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("r1/CLK", "r1/Q", 0.25, 0.5)],
                &[("r1/CLK", "r1/Q", 1.0, 1.5)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0910 clock-network arc under a propagated clock",
            netlist: FLOP,
            sdc: flop(PROPAGATED),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("clk", "r1/CLK", 0.25, 0.5)],
                &[("clk", "r1/CLK", 0.75, 1.0), ("r1/CLK", "r1/Q", 0.25, 0.5)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0909 latch D -> Q and G -> Q arcs",
            netlist: LATCH,
            sdc: LATCH_SDC.to_owned(),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("l1/D", "l1/Q", 0.5, 0.75)],
                &[("l1/G", "l1/Q", 0.25, 0.5)],
                &[("u1/A", "u1/Y", 2.0, 3.0)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0910 latch window under a propagated clock",
            netlist: LATCH,
            sdc: format!("{LATCH_SDC}{PROPAGATED}"),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("clk", "l1/G", 0.5, 1.0)],
                &[("clk", "l1/G", 1.5, 2.0), ("l1/D", "l1/Q", 0.5, 0.75)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0909 change that moves only required times",
            netlist: RECONVERGENT,
            sdc: format!("{FLOP_SDC}set_input_delay 0 -clock clk [get_ports sel]\n"),
            initial: &[("u1/A", "u1/Y", 1.0, 2.0)],
            steps: &[
                &[("m1/B", "m1/Y", 0.0625, 0.125)],
                &[("m1/B", "m1/Y", 0.125, 0.25)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0909 arc from a source without a transition",
            netlist: FLOATING,
            sdc: FLOP_SDC.to_owned(),
            initial: &[("u1/A", "u1/Y", 1.0, 2.0)],
            steps: &[&[("m1/S", "m1/Y", 0.5, 1.0)]],
            moves: false,
        },
        Case {
            name: "STA-REQ-0909 STA-REQ-0911 arcs under timing exceptions",
            netlist: FLOP,
            sdc: flop(&format!("{PROPAGATED}{EXCEPTIONS}")),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("u1/A", "u1/Y", 0.25, 0.5)],
                &[("r1/CLK", "r1/Q", 0.25, 0.5)],
                &[("clk", "r1/CLK", 0.5, 1.0)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0910 STA-REQ-0911 latch window under a propagated clock and exceptions",
            netlist: LATCH,
            sdc: format!(
                "{LATCH_SDC}{PROPAGATED}set_multicycle_path 2 -setup -to [get_pins l1/D]\n"
            ),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("clk", "l1/G", 0.5, 1.0)],
                &[("u1/A", "u1/Y", 1.0, 1.5), ("l1/D", "l1/Q", 0.5, 0.75)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0902 STA-REQ-0909 derated corner",
            netlist: FLOP,
            sdc: flop(&format!("{PROPAGATED}{DERATED}")),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[
                &[("u1/A", "u1/Y", 0.25, 0.5), ("r1/CLK", "r1/Q", 0.25, 0.5)],
                &[("clk", "r1/CLK", 0.5, 1.0)],
            ],
            moves: true,
        },
        Case {
            name: "STA-REQ-0901 STA-REQ-0909 disabled arc",
            netlist: FLOP,
            sdc: flop("set_disable_timing -from A -to Y [get_cells u1]\n"),
            initial: &[("a", "u1/A", 0.0625, 0.125)],
            steps: &[&[("u1/A", "u1/Y", 0.5, 1.0)]],
            moves: false,
        },
    ]
}

fn lib(variant: Variant) -> Library {
    read_text(&library(variant), variant.name()).expect("fixture library")
}

fn session(variant: Variant, netlist: &str, sdc: &str, corners: &[&str]) -> TimingSession {
    let libs = vec![lib(variant)];
    let netlist = read_structural_netlist("deltas.v", netlist, &libs).expect("netlist");
    let corners = corners
        .iter()
        .map(|&c| (c.to_owned(), vec![lib(variant)]))
        .collect();
    TimingSession::new_multi_corner_sdc_str(netlist, corners, sdc, AnalysisOptions::default())
        .expect("session")
}

fn key(s: &TimingSession, name: &str) -> SessionNodeKey {
    s.key_of_name(name)
        .unwrap_or_else(|| panic!("no node {name}"))
}

fn entries(s: &TimingSession, arcs: &[Arc]) -> DelayAnnotations<SessionNodeKey> {
    let mut out = DelayAnnotations::new();
    for &(from, to, early, late) in arcs {
        let delays = ArcDelays::uniform(early, late).expect("finite");
        out.insert(key(s, from), key(s, to), delays);
    }
    out
}

fn merged(
    mut set: DelayAnnotations<SessionNodeKey>,
    delta: &DelayAnnotations<SessionNodeKey>,
) -> DelayAnnotations<SessionNodeKey> {
    for (&(from, to), &delays) in delta.iter() {
        set.insert(from, to, delays);
    }
    set
}

/// Every arrival and required time of every corner, as bits.
fn timing_bits(s: &TimingSession) -> Vec<u64> {
    let mut bits = Vec::new();
    for (c, corner) in s.corners().iter().enumerate() {
        bits.extend(corner.node_values.arr.iter().map(|x| x.to_bits()));
        let backward = s.backward(c).expect("backward state");
        bits.extend(backward.node_req.iter().map(|x| x.to_bits()));
    }
    bits
}

/// The lowered problem that the next incremental update starts from: arc values, start rows
/// and tag maps.
fn lowered_text(s: &TimingSession) -> Vec<String> {
    s.state()
        .lowered
        .iter()
        .map(|l| format!("{:?} {:?} {:?}", l.arc_values, l.starts, l.csr.maps))
        .collect()
}

/// The addresses of the timing graph and of every corner's lowered arcs: a delta keeps both.
fn structure(s: &TimingSession) -> Vec<usize> {
    let mut out = vec![s.graph().arcs().as_ptr() as usize];
    out.extend(
        s.state()
            .lowered
            .iter()
            .map(|l| l.csr.in_arcs.as_ptr() as usize),
    );
    out
}

/// Applies `delta` to `corner` of `fast` through the delta path and of `full` through
/// `set_delay_annotations` with the merged set, then checks both against the full analysis.
fn step(
    fast: &mut TimingSession,
    full: &mut TimingSession,
    batch: &BTreeMap<String, DelayAnnotations<SessionNodeKey>>,
    what: &str,
) {
    let kept = structure(fast);
    fast.merge_delay_annotations(batch)
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(structure(fast), kept, "{what}: graph or lowering rebuilt");
    for (corner, delta) in batch {
        let set = merged(
            full.delay_annotations(corner).cloned().unwrap_or_default(),
            delta,
        );
        assert_eq!(
            fast.delay_annotations(corner),
            Some(&set),
            "{what}: merged set of {corner}"
        );
        full.set_delay_annotations(corner, set)
            .unwrap_or_else(|e| panic!("{what}: full path: {e}"));
    }
    fast.verify_against_full()
        .unwrap_or_else(|e| panic!("{what}: {e:?}"));
    assert_eq!(lowered_text(fast), lowered_text(full), "{what}: lowered");
    assert_eq!(timing_bits(fast), timing_bits(full), "{what}: values");
    for corner in batch.keys() {
        let arcs = |s: &TimingSession| format!("{:?}", s.arc_timing(corner).expect("arc timing"));
        assert_eq!(arcs(fast), arcs(full), "{what}: arc timing of {corner}");
    }
}

fn one(
    corner: &str,
    set: DelayAnnotations<SessionNodeKey>,
) -> BTreeMap<String, DelayAnnotations<SessionNodeKey>> {
    BTreeMap::from([(corner.to_owned(), set)])
}

#[test]
fn deltas_equal_the_full_path_after_every_step() {
    for variant in LIBRARIES {
        for case in cases() {
            let what = format!("{} {}", case.name, variant.name());
            let mut fast = session(variant, case.netlist, &case.sdc, &["default"]);
            fast.set_delay_annotations("default", entries(&fast, case.initial))
                .expect("initial annotations");
            let mut full = fast.clone();
            for (i, arcs) in case.steps.iter().enumerate() {
                let what = format!("{what} step {i}");
                let before = timing_bits(&fast);
                let delta = one("default", entries(&fast, arcs));
                step(&mut fast, &mut full, &delta, &what);
                assert_eq!(
                    timing_bits(&fast) != before,
                    case.moves,
                    "{what}: timing moved"
                );
            }
        }
    }
}

#[test]
fn two_corners_are_updated_before_one_re_time() {
    for variant in LIBRARIES {
        let what = format!("STA-REQ-0907 two corners {}", variant.name());
        let sdc = format!("{FLOP_SDC}{PROPAGATED}");
        let mut fast = session(variant, FLOP, &sdc, &["fast", "slow"]);
        for corner in ["fast", "slow"] {
            fast.set_delay_annotations(corner, entries(&fast, &[("a", "u1/A", 0.0625, 0.125)]))
                .expect("initial annotations");
        }
        let mut full = fast.clone();
        let batch = BTreeMap::from([
            (
                "fast".to_owned(),
                entries(
                    &fast,
                    &[("u1/A", "u1/Y", 0.25, 0.5), ("clk", "r1/CLK", 0.25, 0.5)],
                ),
            ),
            (
                "slow".to_owned(),
                entries(
                    &fast,
                    &[("u2/A", "u2/Y", 0.5, 1.0), ("r1/CLK", "r1/Q", 0.5, 1.0)],
                ),
            ),
        ]);
        step(&mut fast, &mut full, &batch, &what);
    }
}

#[test]
fn a_netlist_edit_re_times_from_the_merged_set() {
    for variant in LIBRARIES {
        let what = format!("STA-REQ-0907 delta, edit, delta {}", variant.name());
        let mut fast = session(variant, FLOP, FLOP_SDC, &["default"]);
        fast.set_delay_annotations("default", entries(&fast, &[("a", "u1/A", 0.0625, 0.125)]))
            .expect("initial annotations");
        let mut full = fast.clone();
        let delta = one("default", entries(&fast, &[("u2/A", "u2/Y", 0.5, 1.0)]));
        step(
            &mut fast,
            &mut full,
            &delta,
            &format!("{what}: first delta"),
        );

        let set = fast.delay_annotations("default").cloned();
        for s in [&mut fast, &mut full] {
            let u1 = s.netlist().find_instance("u1").expect("u1");
            let buf2 = s.ensure_cell("wt_buf_2").expect("wt_buf_2");
            s.swap_cell(u1, buf2).expect("swap");
        }
        assert_eq!(
            fast.delay_annotations("default").cloned(),
            set,
            "{what}: kept"
        );
        fast.verify_against_full()
            .unwrap_or_else(|e| panic!("{what}: after the edit: {e:?}"));
        assert_eq!(
            timing_bits(&fast),
            timing_bits(&full),
            "{what}: after the edit"
        );

        let delta = one("default", entries(&fast, &[("u1/A", "u1/Y", 0.25, 0.5)]));
        step(
            &mut fast,
            &mut full,
            &delta,
            &format!("{what}: second delta"),
        );
    }
}

#[test]
fn a_rejected_batch_leaves_the_session_unchanged() {
    let bad: [(&str, &str); 4] = [
        ("T0091", "an entry that names no arc"),
        ("T0092", "a corner that is not analyzed"),
        ("T0093", "a key that names no node"),
        ("T0094", "a corner without annotations"),
    ];
    for variant in LIBRARIES {
        for (code, why) in bad {
            let what = format!("STA-REQ-0908 {code} {why} {}", variant.name());
            let mut s = session(variant, FLOP, FLOP_SDC, &["fast", "slow", "unannotated"]);
            for corner in ["fast", "slow"] {
                s.set_delay_annotations(corner, entries(&s, &[("a", "u1/A", 0.0625, 0.125)]))
                    .expect("initial annotations");
            }
            let mut last = entries(&s, &[("u1/A", "u1/Y", 0.25, 0.5)]);
            let second = match code {
                "T0091" => {
                    last.insert(
                        key(&s, "u2/Y"),
                        key(&s, "a"),
                        ArcDelays::uniform(1.0, 2.0).expect("finite"),
                    );
                    "slow"
                }
                "T0092" => "zz_not_a_corner",
                "T0093" => {
                    last.insert(
                        key(&s, "u2/Y"),
                        SessionNodeKey::PortBit(u32::MAX),
                        ArcDelays::uniform(1.0, 2.0).expect("finite"),
                    );
                    "slow"
                }
                _ => "unannotated",
            };
            let batch = BTreeMap::from([
                (
                    "fast".to_owned(),
                    entries(&s, &[("u2/A", "u2/Y", 0.5, 1.0)]),
                ),
                (second.to_owned(), last),
            ]);
            let before = (timing_bits(&s), lowered_text(&s));
            let sets: Vec<_> = ["fast", "slow", "unannotated"]
                .map(|c| s.delay_annotations(c).cloned())
                .into();
            let err = s.merge_delay_annotations(&batch).expect_err(&what);
            assert_eq!(err.code().as_deref(), Some(code), "{what}: {err}");
            assert_eq!(
                (timing_bits(&s), lowered_text(&s)),
                before,
                "{what}: timing"
            );
            let after: Vec<_> = ["fast", "slow", "unannotated"]
                .map(|c| s.delay_annotations(c).cloned())
                .into();
            assert_eq!(after, sets, "{what}: annotations");
            s.verify_against_full()
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));

            let mut full = s.clone();
            let good = one("slow", entries(&s, &[("u2/A", "u2/Y", 0.5, 1.0)]));
            step(
                &mut s,
                &mut full,
                &good,
                &format!("{what}: then a valid batch"),
            );
        }
    }
}
