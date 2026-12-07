// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Bounded per-clock CPU reference propagation (STA-REQ-0710 to STA-REQ-0713).
//! Reuses the canonical timing CSR/NLDM/RC records; no clock paths are enumerated.
use super::generated::GeneratedClock;
use super::ideal::IdealClockModel;
use super::{ClockArrival, clock_roots};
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
use rustc_hash::{FxHashMap, FxHashSet};
use rusteda_compute::timing::{NO_PRED, pred_source};
use rusteda_core::job::{Ctx, Diag};
use std::sync::Arc;

/// Immutable arrival/slew results; session snapshots share them through Arc.
#[derive(Debug, Clone)]
pub struct PropagatedClocks {
    values: Vec<Option<ClockRows>>,
    rank: Vec<u32>,
    order: Vec<NodeId>,
    pub(crate) has_spread: bool,
    pub(crate) split_launches: bool,
    all_physical: bool,
}

/// A propagated waveform edge at a physical clock pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClockPoint {
    pub clock: ClockId,
    pub pin: NodeId,
    pub edge: Tr,
    pub tr: Tr,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ClockStep {
    pub pin: NodeId,
    pub tr: Tr,
    pub latency: f64,
    pub point: Option<ClockPoint>,
}

#[derive(Debug, Clone)]
struct SourcePath {
    master: Option<ClockPoint>,
    // Target excluded (it is already a row of the generated clock), ordered back to source.
    between: Vec<ClockStep>,
}

type SourcePaths = FxHashMap<(NodeId, Tr, An), SourcePath>;

/// The propagated values of one clock at the pins its arrivals reach, the only ones
/// [`PropagatedClocks::arrival`] reads: the rows of the level-ordered positions with a present
/// arrival, so that a clock keeps the size of its network rather than of the design
/// (STA-REQ-0713).
#[derive(Debug, Clone)]
struct ClockRows {
    /// The positions with a row, increasing.
    positions: Vec<u32>,
    /// Row `i` holds the arrivals, transitions and selected predecessors of position `positions[i]`.
    values: TimingValues,
    sources: SourcePaths,
}

impl ClockRows {
    /// The rows of the positions of `full` with a finite arrival of any tag, transition or bound.
    fn of(full: &TimingValues, sources: SourcePaths, keep_paths: bool) -> Self {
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
        let mut pred = Vec::new();
        if keep_paths {
            pred.reserve_exact(positions.len() * per_node);
        }
        for &v in &positions {
            let v = v as usize;
            arr.extend_from_slice(&full.arr[v * per_node..(v + 1) * per_node]);
            slew.extend_from_slice(&full.slew[v * 4..(v + 1) * 4]);
            if keep_paths {
                pred.extend_from_slice(&full.pred[v * per_node..(v + 1) * per_node]);
            }
        }
        Self {
            positions,
            values: TimingValues {
                ntags: full.ntags,
                arr,
                slew,
                pred,
            },
            sources,
        }
    }

    /// The row of position `pos`, if its arrival is present.
    fn row(&self, pos: u32) -> Option<usize> {
        self.positions.binary_search(&pos).ok()
    }
}
impl PropagatedClocks {
    pub(crate) fn path(&self, mut point: ClockPoint, an: An) -> (ClockId, Vec<ClockStep>) {
        let mut steps = Vec::new();
        while let Some(rows) = self
            .values
            .get(point.clock.index())
            .and_then(Option::as_ref)
        {
            let Some(row) = rows.row(self.rank[point.pin.index()]) else {
                break;
            };
            let Some(arrival) = self.arrival(point.clock, point.edge, point.pin, point.tr, an)
            else {
                break;
            };
            steps.push(ClockStep {
                pin: point.pin,
                tr: point.tr,
                latency: arrival.latency,
                point: Some(point),
            });
            let predecessor = if rows.values.pred.is_empty() {
                NO_PRED
            } else {
                rows.values
                    .predecessor(row, point.edge.index(), point.tr.index(), an.index())
            };
            if let Some((pos, tr)) = pred_source(predecessor) {
                point.pin = self.order[pos as usize];
                point.tr = Tr::ALL[tr];
            } else if let Some(source) = rows.sources.get(&(point.pin, point.edge, an)) {
                steps.extend_from_slice(&source.between);
                let Some(master) = source.master else { break };
                if master.pin == point.pin && source.between.is_empty() {
                    steps.pop();
                }
                point = master;
            } else {
                break;
            }
        }
        steps.reverse();
        (point.clock, steps)
    }

    pub fn contains(&self, clock: ClockId) -> bool {
        self.values.get(clock.index()).is_some_and(Option::is_some)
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

/// Memory/work preflight before sense tracing, CSR allocation or clock propagation.
#[allow(clippy::too_many_arguments)]
pub fn build_model(
    view: &NetlistView<'_>,
    graph: &TimingGraph,
    lib: &TimingLib,
    loads: &NetLoads,
    wire: &dyn WireModel,
    constraints: &CompiledConstraints,
    options: &AnalysisOptions,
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
        .saturating_add(n.saturating_mul(selected).saturating_mul(192))
        .saturating_add(if selected > 0 {
            n.saturating_mul(320) + e.saturating_mul(192)
        } else {
            0
        })
        .saturating_add(rc);
    let generated = constraints.generated_clocks.order().len() as u64;
    let work = clocks
        .saturating_add(selected)
        .saturating_add(2 * generated)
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
    for (i, selected_here) in selected_node.iter_mut().enumerate() {
        for &(cid, _) in model.node_clocks(NodeId(i as u32)) {
            if constraints.clocks[cid.index()].propagated {
                *selected_here = true;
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
        for &src in &clock.sources {
            if !clock.generated && !matches!(view.node_kind(src), NodeKind::PortBit { .. }) {
                return Err(Diag::error(
                    "T0075",
                    "a primary propagated clock requires a primary-port source",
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
        .filter(|c| c.propagated)
        .flat_map(|c| c.sources.iter().copied())
        .collect();
    let clock_roots = clock_roots(graph, constraints);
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
    lowered.start_drives = crate::engine::prop::starts::port_drives(&driving_cells);
    let mut ordered: Vec<ClockId> = constraints
        .clocks
        .iter()
        .filter(|c| !c.generated)
        .map(|c| c.id)
        .collect();
    ordered.extend_from_slice(constraints.generated_clocks.order());
    let rank: Vec<u32> = (0..view.num_nodes())
        .map(|i| graph.topo_rank(NodeId(i as u32)))
        .collect();
    let original_maps: Vec<_> = lowered.csr.in_arcs.iter().map(|arc| arc.map).collect();
    let empty_map = (lowered.csr.map_ptr.len() - 1) as u32;
    lowered
        .csr
        .map_ptr
        .to_mut()
        .push(lowered.csr.maps.len() as u32);

    let mut propagate_all = |launched: &[(NodeId, [[f64; 2]; 2])],
                             model: &mut IdealClockModel|
     -> Result<Vec<Option<ClockRows>>, Diag> {
        let mut values = vec![None; constraints.clocks.len()];
        for &cid in &ordered {
            let clock = &constraints.clocks[cid.index()];
            if clock.is_virtual() {
                continue;
            }
            let generated = constraints.generated_clocks.get(cid);
            if !clock.propagated {
                if let Some(generated) = generated {
                    for edge in Tr::ALL {
                        for an in An::ALL {
                            let me = generated.master_edges[edge.index()];
                            let arrival = source_arrival(
                                &values,
                                &rank,
                                generated.master,
                                me,
                                generated.source,
                                me,
                                an,
                            )
                            .map_or_else(
                                || model.ideal_generated_source_arrival(cid, generated, edge, an),
                                |(_, arrival)| arrival,
                            );
                            model.set_inherited(cid, edge, an, arrival);
                        }
                    }
                }
                continue;
            }
            let own: FxHashSet<NodeId> = clock.sources.iter().copied().collect();
            let seeds = crate::engine::prop::starts::untagged_seeds(
                view,
                graph,
                constraints,
                &driving_cells,
                &own,
            );
            let mut starts = GraphStartBuilder::new(2);
            seed_slews(graph, &mut starts, seeds.iter().chain(launched));

            let paths = if let Some(generated) = generated {
                generated_seeds(
                    view,
                    graph,
                    lib,
                    loads,
                    wire,
                    constraints,
                    options,
                    model,
                    cid,
                    generated,
                    &clock_roots,
                    &values,
                    &rank,
                    &seeds,
                    launched,
                    &mut starts,
                )?
            } else {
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
                SourcePaths::default()
            };
            for (k, arc) in lowered.csr.in_arcs.to_mut().iter_mut().enumerate() {
                let i = lowered.csr_arc_to_graph_arc[k] as usize;
                arc.map = if let Some(raw) = graph.arcs().get(i)
                    && (own.contains(&raw.dst)
                        || (clock_roots[raw.src.index()] && !own.contains(&raw.src))
                        || raw.kind.is_latch_data())
                {
                    empty_map
                } else {
                    original_maps[k]
                };
            }
            lowered.starts = starts.build();
            lowered.set_wire_values(graph, view, wire, lib, options.max_state_bytes)?;
            let result = lowered
                .propagate(BackendKind::Cpu, Precision::F64, Ctx::NONE)
                .map_err(|e| crate::engine::prop::lower::compute_error_diag(&e))?
                .values;
            values[cid.index()] = Some(ClockRows::of(&result, paths, options.cppr));
        }
        Ok(values)
    };
    let all_physical = constraints
        .clocks
        .iter()
        .filter(|c| !c.is_virtual())
        .all(|c| c.propagated);
    let mut values = propagate_all(&[], &mut model)?;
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
            order: graph.order().to_vec(),
            has_spread: false,
            split_launches: false,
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
        values = propagate_all(&launched, &mut model)?;
    }
    let has_spread = values.iter().flatten().any(|rows| {
        rows.values
            .arr
            .as_chunks::<2>()
            .0
            .iter()
            .any(|a| a[0].is_finite() && a[1].is_finite() && a[0] != a[1])
    });
    // Dense per-launch tag splitting is O(N * F) in memory and time; only enable it
    // for small sequential counts where every launch gets its own propagation tag.
    // On larger designs, propagation stays O(N * #clocks) and CPPR traces launch
    // provenance directly from the winning predecessor chain.
    const DENSE_SPLIT_LAUNCH_CAP: usize = 128;
    let split_launches = options.cppr
        && (has_spread || options.crosstalk)
        && graph.launches().len() <= DENSE_SPLIT_LAUNCH_CAP;
    model.set_propagated(Arc::new(PropagatedClocks {
        values,
        rank,
        order: graph.order().to_vec(),
        has_spread,
        split_launches,
        all_physical,
    }));
    Ok(model)
}

fn seed_slews<'a>(
    graph: &TimingGraph,
    starts: &mut GraphStartBuilder,
    seeds: impl Iterator<Item = &'a (NodeId, [[f64; 2]; 2])>,
) {
    for (node, slew) in seeds {
        for tr in Tr::ALL {
            for an in An::ALL {
                starts.merge_untagged_slew(graph, *node, tr, an, slew[tr.index()][an.index()]);
            }
        }
    }
}

/// Read the master's raw row, including a leaf hidden by a generated clock boundary.
fn source_arrival(
    values: &[Option<ClockRows>],
    rank: &[u32],
    master: ClockId,
    edge: Tr,
    pin: NodeId,
    preferred: Tr,
    an: An,
) -> Option<(ClockPoint, ClockArrival)> {
    [preferred, preferred.opposite()]
        .into_iter()
        .find_map(|tr| {
            let point = ClockPoint {
                clock: master,
                pin,
                edge,
                tr,
            };
            read_source(values, rank, point, an).map(|arrival| (point, arrival))
        })
}

fn read_source(
    values: &[Option<ClockRows>],
    rank: &[u32],
    point: ClockPoint,
    an: An,
) -> Option<ClockArrival> {
    let rows = values.get(point.clock.index())?.as_ref()?;
    let row = rows.row(rank[point.pin.index()])?;
    let latency = rows
        .values
        .arrival(row, point.edge.index(), point.tr.index(), an.index());
    latency.is_finite().then(|| ClockArrival {
        latency,
        slew: rows.values.transition(row, point.tr.index(), an.index()),
    })
}

fn generated_seeds(
    view: &NetlistView<'_>,
    graph: &TimingGraph,
    lib: &TimingLib,
    loads: &NetLoads,
    wire: &dyn WireModel,
    constraints: &CompiledConstraints,
    options: &AnalysisOptions,
    model: &mut IdealClockModel,
    cid: ClockId,
    generated: &GeneratedClock,
    roots: &[bool],
    values: &[Option<ClockRows>],
    rank: &[u32],
    seeds: &[(NodeId, [[f64; 2]; 2])],
    launched: &[(NodeId, [[f64; 2]; 2])],
    starts: &mut GraphStartBuilder,
) -> Result<SourcePaths, Diag> {
    let clock = &constraints.clocks[cid.index()];
    let source = generated.source;
    let master_propagated = values[generated.master.index()].is_some();
    let master_point = |edge, tr| ClockPoint {
        clock: generated.master,
        pin: source,
        edge,
        tr,
    };
    let arrivals = Tr::ALL.map(|edge| {
        An::ALL.map(|an| Tr::ALL.map(|tr| read_source(values, rank, master_point(edge, tr), an)))
    });
    if master_propagated && arrivals.iter().flatten().flatten().all(Option::is_none) {
        return Err(Diag::error(
            "T0075",
            format!(
                "master clock '{}' cannot reach the source of generated clock '{}'",
                constraints.clocks[generated.master.index()].name,
                clock.name
            ),
        ));
    }
    let route = if clock.sources.iter().any(|&target| target != source) {
        let route_graph =
            graph.generated_source_graph(source, &clock.sources, generated.combinational, roots)?;
        let mut route_starts = GraphStartBuilder::new(2);
        seed_slews(
            &route_graph,
            &mut route_starts,
            seeds.iter().chain(launched).filter(|(n, _)| *n != source),
        );
        let senses = model.generated_source_senses(cid);
        for edge in Tr::ALL {
            for an in An::ALL {
                for tr in Tr::ALL {
                    let actual = if master_propagated {
                        arrivals[edge.index()][an.index()][tr.index()]
                    } else if super::pin_trs_for_source_edge(edge, senses).contains(&tr) {
                        Some(model.ideal_arrival(generated.master, edge, source, tr, an))
                    } else {
                        None
                    };
                    if let Some(arrival) = actual {
                        route_starts.merge_bound(
                            &route_graph,
                            source,
                            edge.index() as u32,
                            tr,
                            an,
                            arrival.latency,
                            arrival.slew,
                        );
                    }
                }
            }
        }
        let mut lower = LoweredCorner::lower_cone(
            view,
            &route_graph,
            lib,
            loads,
            2,
            route_starts.build(),
            &ArcTagMaps::new(),
            &[source],
        )?;
        lower.derates = constraints.timing_derate;
        lower.set_wire_values(&route_graph, view, wire, lib, options.max_state_bytes)?;
        let result = lower
            .propagate(BackendKind::Cpu, Precision::F64, Ctx::NONE)
            .map_err(|e| crate::engine::prop::lower::compute_error_diag(&e))?;
        Some((route_graph, result))
    } else {
        None
    };
    let mut paths = SourcePaths::default();
    for &target in &clock.sources {
        for edge in Tr::ALL {
            let me = generated.master_edges[edge.index()];
            for an in An::ALL {
                let mut master = None;
                let mut between = Vec::new();
                let arrival = if let Some((g, r)) = &route
                    && target != source
                {
                    let selected = [me, me.opposite()]
                        .into_iter()
                        .find(|e| an.is_present(r.arrival(g, target, e.index(), edge, an)));
                    let Some(selected) = selected else {
                        return Err(Diag::error(
                            "T0075",
                            format!(
                                "generated clock '{}' has no {:?} source path to '{}'",
                                clock.name,
                                edge,
                                view.node_name_str(target)
                            ),
                        ));
                    };
                    if options.cppr {
                        let (mut n, mut tr) = (target, edge);
                        while let Some((p, pt)) = r.predecessor(g, n, selected.index(), tr, an) {
                            if p == source && master_propagated {
                                master = Some(master_point(selected, pt));
                            } else {
                                between.push(ClockStep {
                                    pin: p,
                                    tr: pt,
                                    latency: r.arrival(g, p, selected.index(), pt, an),
                                    point: None,
                                });
                            }
                            (n, tr) = (p, pt);
                        }
                    }
                    ClockArrival {
                        latency: r.arrival(g, target, selected.index(), edge, an),
                        slew: r.slew(g, target, edge, an),
                    }
                } else {
                    source_arrival(values, rank, generated.master, me, source, edge, an)
                        .map_or_else(
                            || model.ideal_generated_source_arrival(cid, generated, edge, an),
                            |(point, arrival)| {
                                master = Some(point);
                                arrival
                            },
                        )
                };
                if target == clock.sources[0] {
                    model.set_inherited(cid, edge, an, arrival);
                }
                starts.merge_bound(
                    graph,
                    target,
                    edge.index() as u32,
                    edge,
                    an,
                    arrival.latency + model.explicit_source_latency(cid, edge, an),
                    arrival.slew,
                );
                if options.cppr {
                    paths.insert((target, edge, an), SourcePath { master, between });
                }
            }
        }
    }
    Ok(paths)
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
