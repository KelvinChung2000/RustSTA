// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Setup and hold slack and criticality of every propagation arc, per launch and capture clock
//! domain pair (`STA-REQ-0912` to `STA-REQ-0917`).

use std::collections::BTreeMap;

use rayon::prelude::*;
use rusteda_compute::timing::{NONE, TagMapRec, TimingValues, absent};

use super::cone::{CornerBackwardState, SessionNodeKey, arc_delay, propagate_backward_all};
use crate::engine::analysis::CornerAnalysis;
use crate::engine::graph::{ArcKind, DisableReason, TimingGraph};
use crate::engine::prop::checks::SlackRecord;
use crate::engine::prop::lower::LoweredCorner;
use crate::engine::store::layout::canon_f64;
use crate::engine::types::{An, ClockId, NodeId};

/// A criticality in `[0, 1]` (`STA-REQ-0916`).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Criticality(f64);

impl Criticality {
    /// The criticality as a number in `[0, 1]`.
    #[must_use]
    pub fn value(self) -> f64 {
        self.0
    }
}

/// A launch and capture clock domain pair with its normalising time `D_req` (`STA-REQ-0915`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DomainPair {
    /// The launch clock.
    pub launch: ClockId,
    /// The capture clock.
    pub capture: ClockId,
    /// The largest required time in ns of the pair's setup-family check records.
    pub d_req_ns: f64,
}

impl DomainPair {
    /// The criticality of setup slack `slack_ns` in this pair (`STA-REQ-0916`).
    #[must_use]
    pub fn criticality(&self, slack_ns: f64) -> Criticality {
        if self.d_req_ns <= 0.0 {
            return Criticality(1.0);
        }
        Criticality((1.0 - slack_ns / self.d_req_ns).clamp(0.0, 1.0))
    }
}

/// The setup slack of an arc and its criticality, the maximum over its domain pairs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SetupTiming {
    /// The setup slack in ns, the minimum over the domain pairs.
    pub slack_ns: f64,
    /// The criticality, the maximum over the domain pairs.
    pub criticality: Criticality,
}

/// The timing state of one propagation arc (`STA-REQ-0913`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArcTiming {
    /// The graph disables the arc.
    Disabled(DisableReason),
    /// The arc is enabled and no arrival passes it.
    NoArrival,
    /// Arrivals pass the arc; `None` is unconstrained in that bound.
    Propagated {
        /// The setup result, `None` when no setup required time reaches the arc's sink.
        setup: Option<SetupTiming>,
        /// The hold slack in ns, `None` when no hold required time reaches the arc's sink.
        hold_slack_ns: Option<f64>,
    },
}

/// One propagation arc of the timing graph with its timing (`STA-REQ-0912`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArcTimingRow {
    /// The source node.
    pub from: NodeId,
    /// The sink node.
    pub to: NodeId,
    /// The session key of the source node.
    pub from_key: SessionNodeKey,
    /// The session key of the sink node.
    pub to_key: SessionNodeKey,
    /// The kind of the arc.
    pub kind: ArcKind,
    /// The timing of the arc.
    pub timing: ArcTiming,
}

/// The arc timing of one corner: row `i` is graph arc `i` (`STA-REQ-0912` to `STA-REQ-0916`).
#[derive(Debug, Clone, PartialEq)]
pub struct ArcTimingTable {
    pairs: Vec<DomainPair>,
    rows: Vec<ArcTimingRow>,
    pair_slack: Vec<Option<f64>>,
}

impl ArcTimingTable {
    /// The domain pairs with setup checks, ordered by `(launch, capture)`.
    #[must_use]
    pub fn pairs(&self) -> &[DomainPair] {
        &self.pairs
    }

    /// One row per graph arc, in arc index order.
    #[must_use]
    pub fn rows(&self) -> &[ArcTimingRow] {
        &self.rows
    }

    /// The setup slack in ns of arc `arc` in domain pair `pair`, if it has one.
    #[must_use]
    pub fn pair_slack(&self, arc: usize, pair: usize) -> Option<f64> {
        assert!(pair < self.pairs.len(), "domain pair {pair} out of range");
        self.pair_slack[arc * self.pairs.len() + pair]
    }

    /// The criticality of arc `arc` in domain pair `pair`, if it has a setup slack there.
    #[must_use]
    pub fn pair_criticality(&self, arc: usize, pair: usize) -> Option<Criticality> {
        self.pair_slack(arc, pair)
            .map(|s| self.pairs[pair].criticality(s))
    }
}

struct Transfer {
    dst_tag: usize,
    to: usize,
    an: usize,
    arrival: f64,
    delay: f64,
    shift: f64,
}

struct CornerView<'a> {
    graph: &'a TimingGraph,
    lowered: &'a LoweredCorner<'a>,
    values: &'a TimingValues,
}

impl CornerView<'_> {
    fn csr_arc(&self, arc: usize) -> usize {
        let k = self.lowered.graph_arc_to_csr_arc[arc];
        assert!(k != NONE, "enabled graph arc {arc} has no lowered arc");
        k as usize
    }

    fn transfers(&self, arc: usize, mut visit: impl FnMut(Transfer)) {
        let k = self.csr_arc(arc);
        let lowered = self.lowered;
        let in_arc = lowered.csr.in_arcs[k];
        let cls = &lowered.luts.classes[in_arc.class as usize];
        let src_pos = in_arc.src as usize;
        let dst_pos = self.graph.topo_rank(self.graph.arcs()[arc].dst) as usize;
        let ntags = lowered.ntags as usize;
        let recs: &[TagMapRec] = if in_arc.map == NONE {
            &[]
        } else {
            let m = in_arc.map as usize;
            &lowered.csr.maps[lowered.csr.map_ptr[m] as usize..lowered.csr.map_ptr[m + 1] as usize]
        };
        for ti in 0..2 {
            for to in 0..2 {
                if !cls.allows(ti, to) {
                    continue;
                }
                for an in 0..2 {
                    let s = self.values.transition(src_pos, ti, an);
                    if s == absent(an) || !s.is_finite() {
                        continue;
                    }
                    let delay = arc_delay(lowered, k, dst_pos, [ti, to, an], s);
                    let present = |t: usize| {
                        let x = self.values.arrival(src_pos, t, ti, an);
                        (x != absent(an) && x.is_finite()).then_some(x)
                    };
                    if in_arc.map == NONE {
                        for t in 0..ntags {
                            if let Some(arrival) = present(t) {
                                visit(Transfer {
                                    dst_tag: t,
                                    to,
                                    an,
                                    arrival,
                                    delay,
                                    shift: 0.0,
                                });
                            }
                        }
                        continue;
                    }
                    for r in recs {
                        let (src_tag, dst_tag) = (r.src_tag as usize, r.dst_tag as usize);
                        if src_tag >= ntags || dst_tag >= ntags {
                            continue;
                        }
                        let Some(arrival) = present(src_tag) else {
                            continue;
                        };
                        if arrival + r.shift < r.open[an] {
                            continue;
                        }
                        visit(Transfer {
                            dst_tag,
                            to,
                            an,
                            arrival,
                            delay,
                            shift: r.shift,
                        });
                    }
                }
            }
        }
    }

    fn propagates(&self, arc: usize) -> bool {
        let mut any = false;
        self.transfers(arc, |_| any = true);
        any
    }

    fn slacks(&self, arc: usize, required: &CornerBackwardState) -> [f64; 2] {
        let dst = self.graph.arcs()[arc].dst.index();
        let mut worst = [f64::INFINITY; 2];
        self.transfers(arc, |t| {
            let r = required.required(dst, t.dst_tag, t.to, t.an);
            if !r.is_finite() {
                return;
            }
            let at_source = canon_f64(r - t.delay - t.shift);
            let slack = if t.an == An::Late.index() {
                canon_f64(at_source - t.arrival)
            } else {
                canon_f64(t.arrival - at_source)
            };
            worst[t.an] = worst[t.an].min(slack);
        });
        worst
    }
}

fn finite(x: f64) -> Option<f64> {
    x.is_finite().then_some(x)
}

/// The arc timing of `corner`, analyzed over `graph` and its lowered problem `lowered`, with the
/// session keys `node_keys` of the graph's nodes (`STA-REQ-0912` to `STA-REQ-0916`).
#[must_use]
pub fn arc_timing(
    graph: &TimingGraph,
    lowered: &LoweredCorner<'_>,
    corner: &CornerAnalysis,
    node_keys: &[SessionNodeKey],
) -> ArcTimingTable {
    assert!(
        !corner.endpoints.records_released(),
        "arc timing needs the check records of corner '{}'",
        corner.corner_name
    );
    let view = CornerView {
        graph,
        lowered,
        values: &corner.propagated.values,
    };
    let mut by_pair: BTreeMap<(ClockId, ClockId), Vec<SlackRecord>> = BTreeMap::new();
    for rec in &corner.endpoints.records {
        by_pair
            .entry((rec.launch_clock, rec.capture_clock))
            .or_default()
            .push(rec.clone());
    }
    let pairs: Vec<DomainPair> = by_pair
        .iter()
        .filter_map(|(&(launch, capture), recs)| {
            recs.iter()
                .filter(|r| r.kind.data_bound() == An::Late)
                .map(|r| r.required)
                .reduce(f64::max)
                .map(|d_req_ns| DomainPair {
                    launch,
                    capture,
                    d_req_ns,
                })
        })
        .collect();
    let n_arcs = graph.arcs().len();
    let n_pairs = pairs.len();
    let enabled: Vec<bool> = (0..n_arcs)
        .map(|a| graph.arc_disable_reason(a).is_none())
        .collect();
    let mut pair_slack = vec![None; n_arcs * n_pairs];
    let mut hold = vec![f64::INFINITY; n_arcs];
    for (&(launch, capture), recs) in &by_pair {
        let required = propagate_backward_all(
            graph,
            lowered,
            &corner.propagated,
            &corner.node_values,
            recs,
        );
        let slot = pairs
            .iter()
            .position(|p| p.launch == launch && p.capture == capture);
        let slacks: Vec<[f64; 2]> = (0..n_arcs)
            .into_par_iter()
            .map(|a| {
                if enabled[a] {
                    view.slacks(a, &required)
                } else {
                    [f64::INFINITY; 2]
                }
            })
            .collect();
        for (a, [early, late]) in slacks.into_iter().enumerate() {
            hold[a] = hold[a].min(early);
            if let Some(j) = slot {
                pair_slack[a * n_pairs + j] = finite(late);
            }
        }
    }
    let propagates: Vec<bool> = (0..n_arcs)
        .into_par_iter()
        .map(|a| enabled[a] && view.propagates(a))
        .collect();
    let rows = graph
        .arcs()
        .iter()
        .enumerate()
        .map(|(a, arc)| {
            let timing = match graph.arc_disable_reason(a) {
                Some(reason) => ArcTiming::Disabled(reason),
                None if !propagates[a] => ArcTiming::NoArrival,
                None => {
                    let in_pairs = pair_slack[a * n_pairs..(a + 1) * n_pairs]
                        .iter()
                        .zip(&pairs)
                        .filter_map(|(s, p)| s.map(|s| (s, p.criticality(s))));
                    let setup = in_pairs
                        .reduce(|(s0, c0), (s1, c1)| (s0.min(s1), if c1 > c0 { c1 } else { c0 }));
                    ArcTiming::Propagated {
                        setup: setup.map(|(slack_ns, criticality)| SetupTiming {
                            slack_ns,
                            criticality,
                        }),
                        hold_slack_ns: finite(hold[a]),
                    }
                }
            };
            ArcTimingRow {
                from: arc.src,
                to: arc.dst,
                from_key: node_keys[arc.src.index()],
                to_key: node_keys[arc.dst.index()],
                kind: arc.kind,
                timing,
            }
        })
        .collect();
    ArcTimingTable {
        pairs,
        rows,
        pair_slack,
    }
}
