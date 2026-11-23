// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! The worst paths per launch and capture clock domain pair of an analyzed corner, traced over
//! the predecessors of its propagation (`STA-REQ-0918` to `STA-REQ-0921`).

use std::collections::{BTreeMap, BTreeSet};

use rusteda_compute::timing::{TimingValues, pred_source};
use rusteda_core::job::Diag;

use super::cone::SessionNodeKey;
use crate::engine::analysis::CornerAnalysis;
use crate::engine::graph::TimingGraph;
use crate::engine::prop::checks::SlackRecord;
use crate::engine::prop::clocks::{ClockModel, source_edges_for_pin_tr};
use crate::engine::prop::lower::{ArcCandidate, LoweredCorner};
use crate::engine::store::layout::canon_f64;
use crate::engine::types::{An, ClockId, NodeId, TagId, Tr};

/// A pin of a reported path with its propagated arrival (`STA-REQ-0919`, `STA-REQ-0921`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathPin {
    /// The node.
    pub node: NodeId,
    /// The session key of the node.
    pub key: SessionNodeKey,
    /// The propagation tag at the node.
    pub tag: TagId,
    /// The transition at the node.
    pub tr: Tr,
    /// The propagated arrival in ns.
    pub arrival_ns: f64,
}

/// How a reported path starts (`STA-REQ-0921`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathStart {
    /// An input delay or a clock source seeds the first pin.
    Seed,
    /// A clock-to-output launch drives the first pin (`STA-REQ-0918`).
    Launch {
        /// The clock pin of the launches that seed the first pin.
        clock_pin: NodeId,
        /// The clock arrival in ns at the clock pin.
        clock_arrival_ns: f64,
        /// The launch delay in ns: the first pin's arrival less the clock arrival.
        delay_ns: f64,
    },
}

/// One propagation arc of a reported path (`STA-REQ-0918`, `STA-REQ-0919`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathStep {
    /// The graph arc index.
    pub arc: usize,
    /// The shift in ns of the arc's tag map record, `0` for an arc without a tag map.
    pub shift_ns: f64,
    /// The source arrival in ns after the tag map's shift and window clamp.
    pub entry_ns: f64,
    /// The arc delay in ns that the propagation used.
    pub delay_ns: f64,
    /// The sink pin.
    pub pin: PathPin,
}

/// One reported path: its check record, its first pin, its start and its arcs (`STA-REQ-0920`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReportedPath {
    /// The check record of the endpoint.
    pub record: SlackRecord,
    /// The first pin.
    pub start: PathPin,
    /// How the first pin is driven.
    pub launch: PathStart,
    /// The arcs from the first pin to the endpoint, in path order.
    pub steps: Vec<PathStep>,
}

/// The worst paths of one launch and capture clock domain pair (`STA-REQ-0920`).
#[derive(Debug, Clone, PartialEq)]
pub struct DomainPairPaths {
    /// The launch clock.
    pub launch: ClockId,
    /// The capture clock.
    pub capture: ClockId,
    /// The paths, worst first, at most one per endpoint.
    pub paths: Vec<ReportedPath>,
}

struct Tracer<'a> {
    graph: &'a TimingGraph,
    lowered: &'a LoweredCorner<'a>,
    corner: &'a CornerAnalysis,
    node_keys: &'a [SessionNodeKey],
    values: &'a TimingValues,
    an: usize,
}

impl Tracer<'_> {
    fn pin(&self, pos: usize, tag: usize, tr: usize) -> PathPin {
        let node = self.graph.order()[pos];
        PathPin {
            node,
            key: self.node_keys[node.index()],
            tag: TagId(tag as u32),
            tr: Tr::ALL[tr],
            arrival_ns: self.values.arrival(pos, tag, tr, self.an),
        }
    }

    fn step_into(&self, pin: &PathPin) -> Option<(ArcCandidate, PathStep)> {
        let pos = self.graph.topo_rank(pin.node) as usize;
        let (tag, tr) = (pin.tag.index(), pin.tr.index());
        let (src_pos, tr_in) = pred_source(self.values.predecessor(pos, tag, tr, self.an))?;
        let mut best: Option<ArcCandidate> = None;
        self.lowered
            .arc_candidates(self.values, pos, [tag, tr, self.an], |c| {
                let from_pred = c.src_pos == src_pos as usize && c.tr_in == tr_in;
                let closer = |b: &ArcCandidate| {
                    (c.arrival - pin.arrival_ns).abs() < (b.arrival - pin.arrival_ns).abs()
                };
                if from_pred && best.as_ref().is_none_or(closer) {
                    best = Some(c);
                }
            });
        let c = best.unwrap_or_else(|| {
            panic!(
                "the predecessor of node {} offers no arrival (STA-REQ-0921)",
                pin.node.index()
            )
        });
        let in_arc = self.lowered.csr.in_arcs[c.csr_arc];
        let shift_ns = c
            .record
            .map_or(0.0, |r| self.lowered.csr.map(in_arc.map)[r].shift);
        let arc = self.lowered.csr_arc_to_graph_arc[c.csr_arc] as usize;
        Some((
            c,
            PathStep {
                arc,
                shift_ns,
                entry_ns: c.entry,
                delay_ns: c.delay,
                pin: *pin,
            },
        ))
    }

    fn start(&self, pin: &PathPin) -> Result<PathStart, Diag> {
        let an = An::ALL[self.an];
        let tag = self.corner.tags.tag(pin.tag);
        let model = &self.corner.clock_model;
        let mut found: BTreeSet<(NodeId, u64)> = BTreeSet::new();
        for (li, l) in self.graph.launches().iter().enumerate() {
            if l.out_pin != pin.node || self.graph.is_launch_disabled(li) {
                continue;
            }
            for &(cid, bits) in model.pin_clocks(l.clock_pin) {
                if cid != tag.clock || !source_edges_for_pin_tr(l.edge, bits).contains(&tag.edge) {
                    continue;
                }
                let seeds = self.corner.exceptions.start_tag(
                    &self.corner.tags,
                    l.clock_pin,
                    l.edge,
                    cid,
                    tag.edge,
                ) == Some(pin.tag);
                if let (true, Some(ck)) =
                    (seeds, model.arrival(cid, tag.edge, l.clock_pin, l.edge, an))
                {
                    found.insert((l.clock_pin, ck.latency.to_bits()));
                }
            }
        }
        let mut clocks = found.into_iter();
        match (clocks.next(), clocks.next()) {
            (None, _) => Ok(PathStart::Seed),
            (Some((clock_pin, latency)), None) => {
                let latency = f64::from_bits(latency);
                Ok(PathStart::Launch {
                    clock_pin,
                    clock_arrival_ns: latency,
                    delay_ns: canon_f64(pin.arrival_ns - latency),
                })
            }
            (Some((a, _)), Some((b, _))) => Err(Diag::error(
                "T0096",
                format!(
                    "launches from clock pins {} and {} both seed tag {} at node {}; the start of \
                     the path is ambiguous (STA-REQ-0921)",
                    a.index(),
                    b.index(),
                    pin.tag.index(),
                    pin.node.index()
                ),
            )),
        }
    }

    fn trace(&self, record: &SlackRecord) -> Result<ReportedPath, Diag> {
        let end_pos = self.graph.topo_rank(record.endpoint) as usize;
        let end = self.pin(end_pos, record.tag.index(), record.data_tr.index());
        assert_eq!(
            end.arrival_ns.to_bits(),
            record.arrival.to_bits(),
            "the record of node {} has the propagated arrival (STA-REQ-0919)",
            record.endpoint.index()
        );
        let mut steps = Vec::new();
        let mut pin = end;
        while let Some((c, step)) = self.step_into(&pin) {
            steps.push(step);
            pin = self.pin(c.src_pos, c.src_tag, c.tr_in);
            assert!(
                steps.len() <= self.graph.num_nodes(),
                "the predecessors of node {} form a cycle (STA-REQ-0921)",
                record.endpoint.index()
            );
        }
        steps.reverse();
        Ok(ReportedPath {
            record: record.clone(),
            start: pin,
            launch: self.start(&pin)?,
            steps,
        })
    }
}

/// The `per_pair` worst paths of every domain pair of `corner`'s check records of the family of
/// `bound`, over `graph`, its lowered problem `lowered` and the session keys `node_keys`
/// (`STA-REQ-0920`); two launches that seed the start of a path are `T0096`.
pub fn worst_paths(
    graph: &TimingGraph,
    lowered: &LoweredCorner<'_>,
    corner: &CornerAnalysis,
    node_keys: &[SessionNodeKey],
    bound: An,
    per_pair: usize,
) -> Result<Vec<DomainPairPaths>, Diag> {
    assert!(
        !corner.endpoints.records_released(),
        "path reports need the check records of corner '{}'",
        corner.corner_name
    );
    let tracer = Tracer {
        graph,
        lowered,
        corner,
        node_keys,
        values: &corner.propagated.values,
        an: bound.index(),
    };
    let mut by_pair: BTreeMap<(ClockId, ClockId), Vec<&SlackRecord>> = BTreeMap::new();
    for rec in &corner.endpoints.records {
        if rec.kind.data_bound() == bound {
            by_pair
                .entry((rec.launch_clock, rec.capture_clock))
                .or_default()
                .push(rec);
        }
    }
    by_pair
        .into_iter()
        .map(|((launch, capture), mut recs)| {
            recs.sort_by(|a, b| {
                a.slack
                    .total_cmp(&b.slack)
                    .then(a.endpoint.cmp(&b.endpoint))
                    .then(a.data_tr.index().cmp(&b.data_tr.index()))
                    .then(a.tag.cmp(&b.tag))
            });
            let mut seen = BTreeSet::new();
            let paths = recs
                .into_iter()
                .filter(|r| seen.insert(r.endpoint))
                .take(per_pair)
                .map(|r| tracer.trace(r))
                .collect::<Result<_, _>>()?;
            Ok(DomainPairPaths {
                launch,
                capture,
                paths,
            })
        })
        .collect()
}
