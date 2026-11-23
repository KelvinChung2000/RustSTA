// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Bounded per-clock CPU reference propagation (STA-REQ-0710 to STA-REQ-0713).
//! Reuses the canonical timing CSR/NLDM/RC records; no clock paths are enumerated.
use super::ideal::IdealClockModel;
use super::{ClockArrival, SENSE_BOTH};
use crate::engine::delay::annotate::ResolvedAnnotations;
use crate::engine::{
    analysis::AnalysisOptions,
    delay::{load::NetLoads, wire::WireModel},
    graph::{DisableReason, TimingGraph, carries_transition},
    input::{NetlistView, NodeKind, constr::CompiledConstraints, libview::TimingLib},
    prop::lower::{
        ArcTagMaps, BackendKind, GraphStartBuilder, LoweredCorner, Precision, TimingValues,
    },
    types::{An, ClockId, NodeId, Tr},
};
use rusteda_core::job::{Ctx, Diag};
use std::sync::Arc;

/// Immutable arrival/slew results; session snapshots share them through Arc.
#[derive(Debug, Clone)]
pub struct PropagatedClocks {
    values: Vec<Option<ClockRows>>,
    rank: Vec<u32>,
    all_physical: bool,
}

/// The propagated values of one clock at the pins its arrivals reach, the only ones
/// [`PropagatedClocks::arrival`] reads: the rows of the level-ordered positions with a present
/// arrival, so that a clock keeps the size of its network rather than of the design
/// (STA-REQ-0713).
#[derive(Debug, Clone)]
struct ClockRows {
    /// The positions with a row, increasing.
    positions: Vec<u32>,
    /// Row `i` holds the arrivals and transitions of position `positions[i]`; no predecessors.
    values: TimingValues,
}

impl ClockRows {
    /// The rows of the positions of `full` with a finite arrival of any tag, transition or bound.
    fn of(full: &TimingValues) -> Self {
        let per_node = full.ntags as usize * 4;
        let positions: Vec<u32> = (0..full.nodes())
            .filter(|&v| {
                full.arr[v * per_node..(v + 1) * per_node]
                    .iter()
                    .any(|a| a.is_finite())
            })
            .map(|v| v as u32)
            .collect();
        let mut arr = Vec::with_capacity(positions.len() * per_node);
        let mut slew = Vec::with_capacity(positions.len() * 4);
        for &v in &positions {
            let v = v as usize;
            arr.extend_from_slice(&full.arr[v * per_node..(v + 1) * per_node]);
            slew.extend_from_slice(&full.slew[v * 4..(v + 1) * 4]);
        }
        Self {
            positions,
            values: TimingValues {
                ntags: full.ntags,
                arr,
                slew,
                pred: Vec::new(),
            },
        }
    }

    /// The row of position `pos`, if its arrival is present.
    fn row(&self, pos: u32) -> Option<usize> {
        self.positions.binary_search(&pos).ok()
    }
}
impl PropagatedClocks {
    pub fn contains(&self, clock: ClockId) -> bool {
        self.values.get(clock.index()).is_some_and(Option::is_some)
    }
    /// True when any clock has an arrival at `pin`.
    pub fn reaches(&self, pin: NodeId) -> bool {
        let rank = self.rank[pin.index()];
        self.values
            .iter()
            .flatten()
            .any(|rows| rows.row(rank).is_some())
    }
    pub fn scope_name(&self) -> &'static str {
        if self.all_physical {
            "propagated"
        } else {
            "mixed"
        }
    }
    pub fn arrival(
        &self,
        clock: ClockId,
        edge: Tr,
        pin: NodeId,
        tr: Tr,
        an: An,
    ) -> Option<ClockArrival> {
        let rows = self.values.get(clock.index())?.as_ref()?;
        // A position without a row has no finite arrival.
        let row = rows.row(*self.rank.get(pin.index())?)?;
        let latency = rows
            .values
            .arrival(row, edge.index(), tr.index(), an.index());
        if !latency.is_finite() {
            return None;
        }
        Some(ClockArrival {
            latency,
            slew: rows.values.transition(row, tr.index(), an.index()),
        })
    }
}

/// Memory/work preflight before sense tracing, CSR allocation or clock propagation. The clock
/// network takes the annotated delays of `annotations` (`STA-REQ-0902`).
#[allow(clippy::too_many_arguments)]
pub fn build_model(
    view: &NetlistView<'_>,
    graph: &TimingGraph,
    lib: &TimingLib,
    loads: &NetLoads,
    wire: &dyn WireModel,
    constraints: &CompiledConstraints,
    options: &AnalysisOptions,
    annotations: &Arc<ResolvedAnnotations>,
    diags: &mut Vec<Diag>,
) -> Result<IdealClockModel, Diag> {
    let n = graph.num_nodes() as u64;
    let e = graph.arcs().len() as u64;
    let selected = constraints
        .clocks
        .iter()
        .filter(|c| c.propagated && !c.is_virtual())
        .count() as u64;
    let clocks = constraints.clocks.len() as u64;
    // The largest extracted corner bounds the RC state of any one corner.
    let rc = options
        .parasitics
        .iter()
        .map(|p| p.estimated_state_bytes())
        .max()
        .unwrap_or(0);
    let state = n
        .saturating_mul(clocks.max(1))
        .saturating_mul(320)
        .saturating_add(n.saturating_mul(selected).saturating_mul(128))
        .saturating_add(if selected > 0 {
            n.saturating_mul(320) + e.saturating_mul(192)
        } else {
            0
        })
        .saturating_add(rc);
    let work = clocks
        .saturating_add(selected)
        .saturating_mul(n.saturating_add(e));
    if clocks.saturating_mul(2) > options.tag_budget as u64 {
        crate::engine::prop::tags::TagTable::for_clocks_with_budget(
            clocks as usize,
            options.tag_budget,
        )?;
    }
    if state > options.max_state_bytes || work > options.max_state_bytes / 8 {
        return Err(Diag::error(
            "T0023",
            format!(
                "propagation state/work budget exceeded including clocks: {state} bytes, {work} visits; --max-state-gib and tag budget bound clock propagation"
            ),
        ));
    }
    let mut model = IdealClockModel::build(graph, constraints);
    if selected == 0 {
        return Ok(model);
    }
    let mut selected_node = vec![false; view.num_nodes()];
    let mut ambiguous = vec![false; constraints.clocks.len()];
    for (i, selected_here) in selected_node.iter_mut().enumerate() {
        for &(cid, bits) in model.node_clocks(NodeId(i as u32)) {
            if constraints.clocks[cid.index()].propagated {
                *selected_here = true;
                ambiguous[cid.index()] |= bits == SENSE_BOTH;
            }
        }
    }
    for (i, arc) in graph.arcs().iter().enumerate() {
        if (arc.kind.is_latch_data() && !graph.is_arc_disabled(i)
            || graph.arc_disable_reason(i) == Some(DisableReason::LoopBreak))
            && selected_node[arc.src.index()]
        {
            return Err(Diag::error(
                "T0075",
                "clock propagation through a latch data arc or clock loop is unsupported",
            ));
        }
    }
    for (ci, clock) in constraints.clocks.iter().enumerate() {
        if !clock.propagated || clock.is_virtual() {
            continue;
        }
        let cid = ClockId(ci as u32);
        if clock.network_latency_ns.iter().flatten().any(|&v| v != 0.0)
            || clock.transition_ns.iter().flatten().any(|&v| v != 0.0)
            || constraints
                .clock_latencies
                .iter()
                .any(|l| !l.source && l.clock.is_none_or(|c| c == cid))
        {
            diags.push(Diag::warning("T0076",format!("clock {}: propagated network replaces ideal network latency/transition annotations; source driving-cell/input-transition annotations are used",clock.name)));
        }
        if ambiguous[ci] {
            return Err(Diag::error(
                "T0075",
                "non-unate/reconvergent inversion clock network is unsupported",
            ));
        }
        for &src in &clock.sources {
            if !matches!(view.node_kind(src), NodeKind::PortBit { .. }) {
                return Err(Diag::error(
                    "T0075",
                    "propagated clock requires a primary-port source; internal clock sources are unsupported",
                ));
            }
        }
    }
    // Transitions are a property of the pin, not of the clock: every clock's propagation also
    // starts the transitions of the other input ports and of the tie cells, without arrivals, so
    // that a clock pin's transition merges every arc into it as in the data propagation
    // (`STA-REQ-0117`).
    let driving_cells = crate::engine::prop::starts::driving_cell_effects(
        view,
        graph,
        lib,
        constraints,
        &crate::engine::prop::starts::canonical_net_totals(view, loads),
        loads,
        &constraints.timing_derate,
    );
    if driving_cells
        .values()
        .flatten()
        .flatten()
        .flatten()
        .any(|effect| !effect.incr_delay_ns.is_finite() || !effect.slew_ns.is_finite())
    {
        return Err(Diag::error(
            "T0077",
            "nonfinite driving-cell waveform; the extracted driver requires characterized load sensitivity",
        ));
    }
    // Arrivals start only at the sources of the propagated clocks, and only the values of the
    // pins they reach are read: the lowering keeps the arcs those values depend on.
    let roots: Vec<NodeId> = constraints
        .clocks
        .iter()
        .filter(|c| c.propagated && !c.is_virtual())
        .flat_map(|c| c.sources.iter().copied())
        .collect();
    let mut lowered = LoweredCorner::lower_cone(
        view,
        graph,
        lib,
        loads,
        2,
        GraphStartBuilder::new(2).build(),
        &ArcTagMaps::new(),
        &roots,
    )?;
    lowered.derates = constraints.timing_derate;
    lowered.annotations = annotations.clone();
    lowered.start_drives = crate::engine::prop::starts::port_drives(&driving_cells);
    let mut propagate_all = |launched: &[(NodeId, [[f64; 2]; 2])],
                             model: &IdealClockModel|
     -> Result<Vec<Option<ClockRows>>, Diag> {
        let mut values = Vec::with_capacity(constraints.clocks.len());
        for (ci, clock) in constraints.clocks.iter().enumerate() {
            if !clock.propagated || clock.is_virtual() {
                values.push(None);
                continue;
            }
            let cid = ClockId(ci as u32);
            let mut starts = GraphStartBuilder::new(2);
            let own: rustc_hash::FxHashSet<NodeId> = clock.sources.iter().copied().collect();
            let seeds = crate::engine::prop::starts::untagged_seeds(
                view,
                graph,
                constraints,
                &driving_cells,
                &own,
            );
            for (node, slew) in seeds.iter().chain(launched) {
                for tr in Tr::ALL {
                    for an in An::ALL {
                        starts.merge_untagged_slew(
                            graph,
                            *node,
                            tr,
                            an,
                            slew[tr.index()][an.index()],
                        );
                    }
                }
            }
            for &src in &clock.sources {
                for edge in Tr::ALL {
                    let mut arr = [0.0; 2];
                    let mut slew = [0.0; 2];
                    for an in An::ALL {
                        let (increment, transition) =
                            crate::engine::prop::starts::resolve_port_drive(
                                &driving_cells,
                                constraints,
                                src,
                                edge,
                                an,
                            );
                        arr[an.index()] = model.source_latency(cid, edge, an) + increment;
                        slew[an.index()] = transition;
                    }
                    starts.set_tagged(graph, src, edge.index() as u32, edge, arr, slew);
                }
            }
            lowered.starts = starts.build();
            lowered.set_wire_values(graph, view, wire, lib, options.max_state_bytes)?;
            let result = lowered
                .propagate(BackendKind::Cpu, Precision::F64, Ctx::NONE)
                .map_err(|e| crate::engine::prop::lower::compute_error_diag(&e))?
                .values;
            // Only the pins with an arrival are read; predecessors are not clock paths.
            values.push(Some(ClockRows::of(&result)));
        }
        Ok(values)
    };
    let rank: Vec<u32> = (0..view.num_nodes())
        .map(|i| graph.topo_rank(NodeId(i as u32)))
        .collect();
    let all_physical = constraints
        .clocks
        .iter()
        .filter(|c| !c.is_virtual())
        .all(|c| c.propagated);
    let mut values = propagate_all(&[], &model)?;
    // A launched signal that enters the clock network (a flop output into a clock gate or a clock
    // multiplexer select) merges its transition there as in the data propagation: the outputs
    // of the launches whose transitions reach a clock pin seed the next propagation with the
    // transitions that the previous one gives their clock pins, until these no longer change
    // (one more propagation per launch stage in series, `STA-REQ-0714`).
    let feeds = launches_into_network(graph, &selected_node);
    let stages = feeds.iter().filter(|&&f| f).count();
    let mut launched: Vec<(NodeId, [[f64; 2]; 2])> = Vec::new();
    for pass in 1..=stages {
        model.set_propagated(Arc::new(PropagatedClocks {
            values,
            rank: rank.clone(),
            all_physical,
        }));
        let next = crate::engine::prop::starts::launch_transitions(
            view, graph, lib, &model, loads, &feeds,
        )?;
        values = model
            .take_propagated()
            .and_then(|p| Arc::try_unwrap(p).ok())
            .map(|p| p.values)
            .ok_or_else(|| Diag::error("T0023", "propagated clock values are shared"))?;
        if next == launched {
            break;
        }
        if work.saturating_mul(pass as u64 + 1) > options.max_state_bytes / 8 {
            return Err(Diag::error(
                "T0023",
                format!(
                    "propagation work budget exceeded by {} clock propagations for launches into the clock network; --max-state-gib bounds clock propagation",
                    pass + 1
                ),
            ));
        }
        launched = next;
        // The previous clock values are not needed any more: release them before the next
        // propagation, so that at most one set is retained (STA-REQ-0713).
        drop(std::mem::take(&mut values));
        values = propagate_all(&launched, &model)?;
    }
    model.set_propagated(Arc::new(PropagatedClocks {
        values,
        rank,
        all_physical,
    }));
    Ok(model)
}

/// Per launch arc of `graph`, true when it launches (enabled, and a clock reaches its clock pin)
/// and its output's transition reaches a pin of `network` through the arcs that carry
/// transitions (`STA-REQ-0117`): the enabled arcs, the arcs that logic values disable and the
/// launch arcs that carry only their transition. One backward pass over those arcs (`O(V + E)`).
fn launches_into_network(graph: &TimingGraph, network: &[bool]) -> Vec<bool> {
    let n = graph.num_nodes();
    let mut reaches: Vec<bool> = (0..n)
        .map(|i| network.get(i).copied().unwrap_or(false))
        .collect();
    if !reaches.iter().any(|&r| r) {
        return vec![false; graph.launches().len()];
    }
    // Incoming adjacency (CSR) of the arcs that carry transitions.
    let edges: Vec<(u32, u32)> = graph
        .arcs()
        .iter()
        .enumerate()
        .filter(|(ai, _)| carries_transition(graph.arc_disable_reason(*ai)))
        .map(|(_, a)| (a.dst.0, a.src.0))
        .chain(
            graph
                .launches()
                .iter()
                .enumerate()
                .filter(|(li, _)| graph.launch_carries_transition(*li))
                .map(|(_, l)| (l.out_pin.0, l.clock_pin.0)),
        )
        .collect();
    let mut off = vec![0u32; n + 1];
    for &(d, _) in &edges {
        off[d as usize + 1] += 1;
    }
    for i in 0..n {
        off[i + 1] += off[i];
    }
    let mut fill = off.clone();
    let mut src = vec![0u32; edges.len()];
    for &(d, s) in &edges {
        src[fill[d as usize] as usize] = s;
        fill[d as usize] += 1;
    }
    let mut stack: Vec<u32> = (0..n as u32).filter(|&i| reaches[i as usize]).collect();
    while let Some(v) = stack.pop() {
        for &s in &src[off[v as usize] as usize..off[v as usize + 1] as usize] {
            if !reaches[s as usize] {
                reaches[s as usize] = true;
                stack.push(s);
            }
        }
    }
    graph
        .launches()
        .iter()
        .enumerate()
        .map(|(li, l)| {
            (graph.is_ideal_launch(li)
                || !graph.is_launch_disabled(li) && !graph.launch_carries_transition(li))
                && reaches[l.out_pin.index()]
        })
        .collect()
}
