// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Delay deltas merged into a timing session and re-timed without a rebuild (`owner: E11`;
//! `STA-REQ-0907` to `STA-REQ-0911`).

use std::collections::BTreeMap;
use std::sync::Arc;

use rusteda_compute::ComputeError;
use rusteda_compute::timing::{
    ArcValues, NONE, Request, StartRows, TagMapRec, TimingValues, absent,
};
use rusteda_core::job::{Ctx, Diag};
use rusteda_core::liberty::Library;

use super::annotate::node_of;
use super::cone::{
    CornerBackwardState, IncrementalStats, NodeMapping, PriorArcs, propagate_backward_cone,
};
use super::edit::SessionError;
use super::session::TimingSession;
use crate::engine::analysis::{
    AnalysisOptions, AnalysisSummary, CornerAnalysis, CornerCheckInputs, CornerChecks,
    CornerRetime, check_corner,
};
use crate::engine::delay::annotate::{
    ArcDelays, ArcEnds, DelayAnnotations, ResolvedAnnotations, no_arc_error,
};
use crate::engine::graph::TimingGraph;
use crate::engine::input::NetlistView;
use crate::engine::input::constr::CompiledConstraints;
use crate::engine::limits::static_transitions;
use crate::engine::prop::clocks::ideal::IdealClockModel;
use crate::engine::prop::clocks::propagated::build_model;
use crate::engine::prop::cppr::NoCppr;
use crate::engine::prop::exceptions::ExceptionContext;
use crate::engine::prop::latch::build_latch_tag_maps;
use crate::engine::prop::lower::{self, ArcTagMaps, LoweredCorner, LoweredResult};
use crate::engine::prop::starts::build_start_rows;
use crate::engine::types::{An, CornerId, NodeId, Tr};

use super::SessionNodeKey;

#[derive(Debug, Clone)]
pub(super) struct DeltaIndex {
    ends: ArcEnds,
    waves: Vec<Vec<u8>>,
}

impl DeltaIndex {
    fn new(graph: &TimingGraph, lowered: &[LoweredCorner<'static>]) -> Self {
        Self {
            ends: ArcEnds::new(graph),
            waves: lowered.iter().map(wave_transitions).collect(),
        }
    }
}

fn wave_transitions(lowered: &LoweredCorner<'static>) -> Vec<u8> {
    let csr = &lowered.csr;
    let n = csr.nodes();
    let mut bits = vec![0u8; n];
    for v in 0..n {
        let mut own = 0u8;
        if let Some(k) = lowered.starts.find(v as u32) {
            for (j, &s) in lowered.starts.slew[k * 4..k * 4 + 4].iter().enumerate() {
                if s != absent(j % 2) {
                    own |= 1 << j;
                }
            }
        }
        for in_arc in &csr.in_arcs[csr.in_ptr[v] as usize..csr.in_ptr[v + 1] as usize] {
            let cls = lowered.luts.classes[in_arc.class as usize];
            let src = bits[in_arc.src as usize];
            for ti in 0..2 {
                for to in 0..2 {
                    if !cls.allows(ti, to) {
                        continue;
                    }
                    for an in 0..2 {
                        if src & (1 << (ti * 2 + an)) != 0 {
                            own |= 1 << (to * 2 + an);
                        }
                    }
                }
            }
        }
        bits[v] = own;
    }
    bits
}

struct Entry {
    from: NodeId,
    to: NodeId,
    arcs: Vec<u32>,
    launches: Vec<u32>,
    delays: ArcDelays,
}

struct CornerDelta {
    corner: usize,
    name: String,
    entries: Vec<Entry>,
    merged: DelayAnnotations<SessionNodeKey>,
}

struct Retimed {
    annotations: Arc<ResolvedAnnotations>,
    clock_model: Option<IdealClockModel>,
    latch_maps: Option<ArcTagMaps>,
    propagated: LoweredResult,
    node_values: TimingValues,
    exceptions: ExceptionContext,
    checks: CornerChecks,
    diags: Vec<Diag>,
    backward: Option<CornerBackwardState>,
    stats: IncrementalStats,
}

#[derive(Default)]
struct Undo {
    starts: Option<StartRows>,
    maps: Option<Vec<TagMapRec>>,
    arc_values: Vec<(usize, ArcValues)>,
}

impl Undo {
    fn revert(self, lowered: &mut LoweredCorner<'static>) {
        if let Some(starts) = self.starts {
            lowered.starts = starts;
        }
        if let Some(maps) = self.maps {
            lowered.csr.maps = maps.into();
        }
        for (k, values) in self.arc_values {
            lowered.arc_values[k] = values;
        }
    }
}

struct RetimeInputs<'a> {
    netview: &'a NetlistView<'a>,
    graph: &'a TimingGraph,
    constraints: &'a CompiledConstraints,
    options: &'a AnalysisOptions,
    constant: &'a [bool],
    prior: &'a CornerAnalysis,
    retime: &'a CornerRetime,
    backward: Option<&'a CornerBackwardState>,
    waves: &'a [u8],
}

impl TimingSession {
    /// Merges `batch`, annotated arc delays by corner, into the annotations of the session and
    /// re-times every corner it names in one update, without a rebuild (`STA-REQ-0907` to
    /// `STA-REQ-0911`). An entry replaces the annotation of its arcs, if any. The timing equals
    /// [`TimingSession::set_delay_annotations`] with the merged sets, bit for bit. A rejected
    /// batch, or an update that fails, leaves the session unchanged (`STA-REQ-0908`).
    pub fn merge_delay_annotations(
        &mut self,
        batch: &BTreeMap<String, DelayAnnotations<SessionNodeKey>>,
    ) -> Result<IncrementalStats, SessionError> {
        let index = match self.retime.index.take() {
            Some(index) => index,
            None => DeltaIndex::new(&self.state.graph, &self.state.lowered),
        };
        let validated = self.validate_delta(batch, &index.ends);
        let result = validated.and_then(|deltas| self.apply_delta(&deltas, &index.waves));
        self.retime.index = Some(index);
        result.map_err(|d| SessionError::Diag(vec![d]))
    }

    fn validate_delta(
        &self,
        batch: &BTreeMap<String, DelayAnnotations<SessionNodeKey>>,
        ends: &ArcEnds,
    ) -> Result<Vec<CornerDelta>, Diag> {
        let mut deltas = Vec::new();
        for (name, set) in batch.iter().filter(|(_, set)| !set.is_empty()) {
            let corner = self
                .state
                .corners
                .iter()
                .position(|c| c.corner_name == *name)
                .ok_or_else(|| {
                    Diag::error(
                        "T0092",
                        format!(
                            "a delay delta names corner '{name}', which is not analyzed \
                             (STA-REQ-0908)"
                        ),
                    )
                })?;
            let earlier = self
                .annotations
                .get(name)
                .filter(|a| !a.is_empty())
                .ok_or_else(|| {
                    Diag::error(
                        "T0094",
                        format!(
                            "a delay delta names corner '{name}', which has no delay \
                             annotations to merge into; set them first (STA-REQ-0908)"
                        ),
                    )
                })?;
            let mut entries = Vec::with_capacity(set.len());
            let mut unknown = Vec::new();
            for (&(from_key, to_key), &delays) in set.iter() {
                let from = node_of(&self.key_index, name, from_key)?;
                let to = node_of(&self.key_index, name, to_key)?;
                let (arcs, launches) = (ends.arcs(from, to), ends.launches(from, to));
                if arcs.is_empty() && launches.is_empty() {
                    unknown.push((from, to));
                }
                entries.push(Entry {
                    from,
                    to,
                    arcs,
                    launches,
                    delays,
                });
            }
            if !unknown.is_empty() {
                return Err(no_arc_error(name, &unknown));
            }
            let mut merged = earlier.clone();
            for (&(from, to), &delays) in set.iter() {
                merged.insert(from, to, delays);
            }
            deltas.push(CornerDelta {
                corner,
                name: name.clone(),
                entries,
                merged,
            });
        }
        Ok(deltas)
    }

    fn apply_delta(
        &mut self,
        deltas: &[CornerDelta],
        waves: &[Vec<u8>],
    ) -> Result<IncrementalStats, Diag> {
        let mut stats = IncrementalStats {
            total_nodes: self.state.graph.num_nodes(),
            ..IncrementalStats::default()
        };
        if deltas.is_empty() {
            self.last_stats = stats;
            return Ok(stats);
        }
        let libs: Vec<&[Library]> = self.corner_libs.iter().map(|(_, l)| l.as_slice()).collect();
        let netview = NetlistView::with_corners(&self.retime.frozen, &libs)
            .map_err(|e| Diag::error(e.code(), e.to_string()))?;
        let mut done: Vec<(usize, Retimed, Undo)> = Vec::with_capacity(deltas.len());
        for delta in deltas {
            let c = delta.corner;
            let input = RetimeInputs {
                netview: &netview,
                graph: &self.state.graph,
                constraints: &self.state.constraints,
                options: &self.options.analysis,
                constant: &self.retime.constant,
                prior: &self.state.corners[c],
                retime: &self.retime.corners[c],
                backward: self.state.backward.get(c),
                waves: &waves[c],
            };
            let lowered = &mut self.state.lowered[c];
            let mut undo = Undo::default();
            match retime_corner(&input, delta, lowered, &mut undo) {
                Ok(retimed) => done.push((c, retimed, undo)),
                Err(d) => {
                    undo.revert(lowered);
                    for (c, _, undo) in done.into_iter().rev() {
                        undo.revert(&mut self.state.lowered[c]);
                    }
                    return Err(d);
                }
            }
        }
        drop(netview);

        let old_corner_diags: usize = self.state.corners.iter().map(|c| c.diags.len()).sum();
        let shared = self.state.diags.len() - old_corner_diags;
        for (c, retimed, _) in done {
            let r = retimed.stats;
            stats.forward_seeds = stats.forward_seeds.max(r.forward_seeds);
            stats.forward_nodes_evaluated += r.forward_nodes_evaluated;
            stats.forward_nodes_changed = stats.forward_nodes_changed.max(r.forward_nodes_changed);
            stats.backward_seeds = stats.backward_seeds.max(r.backward_seeds);
            stats.backward_nodes_evaluated += r.backward_nodes_evaluated;
            stats.backward_nodes_changed =
                stats.backward_nodes_changed.max(r.backward_nodes_changed);
            let ca = &mut self.state.corners[c];
            ca.annotations = Arc::clone(&retimed.annotations);
            self.state.lowered[c].annotations = retimed.annotations;
            if let Some(clock_model) = retimed.clock_model {
                ca.clock_model = clock_model;
            }
            if let Some(latch_maps) = retimed.latch_maps {
                ca.latch_maps = latch_maps;
            }
            ca.propagated = retimed.propagated;
            ca.node_values = retimed.node_values;
            ca.exceptions = retimed.exceptions;
            ca.unanalyzed_arcs = retimed.checks.unanalyzed_arcs;
            ca.limits = retimed.checks.limits;
            ca.gating_sites = retimed.checks.gating_sites;
            ca.endpoints = retimed.checks.endpoints;
            ca.diags = retimed.diags;
            if let Some(backward) = retimed.backward {
                self.state.backward[c] = backward;
            }
        }
        self.state.diags.truncate(shared);
        for ca in &self.state.corners {
            self.state.diags.extend(ca.diags.iter().cloned());
        }
        let summary = AnalysisSummary::of(&self.state.constraints, &self.state.corners);
        self.state.scope = summary.scope;
        self.state.completeness = summary.completeness;
        self.state.sta_summary = summary.sta_summary;
        self.state.sta_status = summary.sta_status;

        for delta in deltas {
            let by_node = Arc::make_mut(
                self.options
                    .analysis
                    .annotations
                    .get_mut(&delta.name)
                    .expect("a validated corner has annotations"),
            );
            for e in &delta.entries {
                by_node.insert(e.from, e.to, e.delays);
            }
            self.annotations
                .insert(delta.name.clone(), delta.merged.clone());
        }
        self.last_stats = stats;
        Ok(stats)
    }
}

fn retime_corner(
    input: &RetimeInputs<'_>,
    delta: &CornerDelta,
    lowered: &mut LoweredCorner<'static>,
    undo: &mut Undo,
) -> Result<Retimed, Diag> {
    let RetimeInputs {
        netview,
        graph,
        constraints,
        options,
        constant,
        prior,
        retime,
        backward,
        waves,
    } = *input;
    let mut resolved = (*prior.annotations).clone();
    for e in &delta.entries {
        resolved.set(graph, &e.arcs, &e.launches, e.delays);
    }
    let resolved = Arc::new(resolved);

    let clock_touched = delta
        .entries
        .iter()
        .any(|e| !e.arcs.is_empty() && prior.clock_model.has_propagated_arrival(e.from));
    let clock_model = if clock_touched {
        let mut scratch = Vec::new();
        Some(build_model(
            netview,
            graph,
            &prior.lib,
            &prior.net_loads,
            &prior.wire_model,
            constraints,
            options,
            &resolved,
            &mut scratch,
        )?)
    } else {
        None
    };
    let clocks = clock_model.as_ref().unwrap_or(&prior.clock_model);

    let mut seeds: Vec<u32> = Vec::new();
    let mut backward_changed = vec![false; graph.num_nodes()];
    if clock_touched || delta.entries.iter().any(|e| !e.launches.is_empty()) {
        let rows = build_start_rows(
            netview,
            graph,
            &prior.lib,
            constraints,
            clocks,
            &prior.tags,
            &retime.exceptions,
            &prior.net_loads,
            &constraints.timing_derate,
            &resolved,
        )?
        .rows;
        seeds.extend(changed_start_rows(&lowered.starts, &rows, lowered.ntags));
        undo.starts = Some(std::mem::replace(&mut lowered.starts, rows));
    }
    let latch_maps = if clock_touched {
        let mut exceptions = retime.exceptions.clone();
        let maps = build_latch_tag_maps(
            graph,
            constraints,
            clocks,
            &NoCppr,
            &prior.tags,
            &mut exceptions,
        )?;
        patch_tag_maps(
            graph,
            &prior.latch_maps,
            &maps,
            lowered,
            undo,
            &mut seeds,
            &mut backward_changed,
        )?;
        Some(maps)
    } else {
        None
    };

    let edits = arc_value_edits(graph, delta, &resolved, lowered, waves);
    for &(k, _) in &edits {
        backward_changed[lowered.csr.in_arcs[k as usize].src as usize] = true;
    }
    seeds.sort_unstable();
    seeds.dedup();

    let compute = |e: ComputeError| lower::compute_error_diag(&e);
    let (values, propagation, changed) = {
        let mut session = lowered
            .open_session(options.backend, options.precision)
            .map_err(compute)?;
        session
            .write_values(&prior.propagated.values)
            .map_err(compute)?;
        session.set_arc_values(&edits).map_err(compute)?;
        let propagation = session
            .propagate(&Request::cone(&seeds).with_ctx(Ctx::NONE))
            .map_err(compute)?;
        let changed = session.changed().unwrap_or(&[]).to_vec();
        (session.into_values(), propagation, changed)
    };
    for &(k, values) in &edits {
        let k = k as usize;
        undo.arc_values
            .push((k, std::mem::replace(&mut lowered.arc_values[k], values)));
    }
    let propagated = LoweredResult {
        values,
        stats: propagation,
        lower_s: lowered.lower_s,
    };
    let node_values = propagated.to_node_order(graph);
    let statics = static_transitions(
        graph,
        netview,
        &prior.lib,
        lowered,
        &prior.wire_model,
        &prior.net_loads,
        &node_values,
        constant,
    );
    let mut exceptions = retime.exceptions.clone();
    let mut diags = prior.diags[..retime.setup_diags].to_vec();
    let checks = check_corner(
        &CornerCheckInputs {
            corner_id: CornerId(delta.corner as u32),
            corner_name: &delta.name,
            netview,
            graph,
            lib: &prior.lib,
            constraints,
            options,
            constant,
            statics: &statics,
            net_loads: &prior.net_loads,
            clock_model: clocks,
            tags: &prior.tags,
            node_values: &node_values,
            ctx: Ctx::NONE,
        },
        &mut exceptions,
        &mut diags,
    )?;

    let mut stats = IncrementalStats {
        total_nodes: graph.num_nodes(),
        forward_seeds: seeds.len() + edits.len(),
        forward_nodes_evaluated: propagated.stats.nodes_evaluated as usize,
        forward_nodes_changed: changed.len(),
        ..IncrementalStats::default()
    };
    let backward = backward.map(|old| {
        let (state, seeds, evaluated, changed_n) = propagate_backward_cone(
            PriorArcs::Patched(&backward_changed),
            &prior.node_values,
            old,
            graph,
            lowered,
            &propagated,
            &node_values,
            &changed,
            &checks.endpoints.records,
            &NodeMapping::identity(graph.num_nodes()),
        );
        stats.backward_seeds = seeds;
        stats.backward_nodes_evaluated = evaluated;
        stats.backward_nodes_changed = changed_n;
        state
    });
    Ok(Retimed {
        annotations: resolved,
        clock_model,
        latch_maps,
        propagated,
        node_values,
        exceptions,
        checks,
        diags,
        backward,
        stats,
    })
}

fn changed_start_rows(old: &StartRows, new: &StartRows, ntags: u32) -> Vec<u32> {
    let same = |a: &[f64], b: &[f64]| {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    };
    let mut changed = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.node.len() || j < new.node.len() {
        let (o, n) = (old.node.get(i).copied(), new.node.get(j).copied());
        match (o, n) {
            (Some(o), Some(n)) if o == n => {
                let ((oa, os), (na, ns)) = (old.row(i, ntags), new.row(j, ntags));
                if !same(oa, na) || !same(os, ns) {
                    changed.push(o);
                }
                i += 1;
                j += 1;
            }
            (Some(o), Some(n)) if o < n => {
                changed.push(o);
                i += 1;
            }
            (Some(o), None) => {
                changed.push(o);
                i += 1;
            }
            (_, Some(n)) => {
                changed.push(n);
                j += 1;
            }
            (None, None) => unreachable!("the loop runs while a row is left"),
        }
    }
    changed
}

fn patch_tag_maps(
    graph: &TimingGraph,
    old: &ArcTagMaps,
    new: &ArcTagMaps,
    lowered: &mut LoweredCorner<'static>,
    undo: &mut Undo,
    seeds: &mut Vec<u32>,
    backward_changed: &mut [bool],
) -> Result<(), Diag> {
    let layout_changed = || {
        Diag::error(
            "T0100",
            "a delay delta changed which latch arcs carry tag maps, or their record counts; \
             re-time with set_delay_annotations (STA-REQ-0910)",
        )
    };
    if old.len() != new.len() {
        return Err(layout_changed());
    }
    let mut patches = Vec::new();
    for ((old_arc, old_recs), (new_arc, new_recs)) in old.iter().zip(new.iter()) {
        if old_arc != new_arc || old_recs.len() != new_recs.len() {
            return Err(layout_changed());
        }
        if bytemuck::cast_slice::<TagMapRec, u8>(old_recs)
            == bytemuck::cast_slice::<TagMapRec, u8>(new_recs)
        {
            continue;
        }
        let k = lowered.graph_arc_to_csr_arc[new_arc as usize];
        if k == NONE {
            continue;
        }
        patches.push((k as usize, new_recs));
    }
    if patches.is_empty() {
        return Ok(());
    }
    undo.maps = Some(lowered.csr.maps.to_vec());
    for (k, recs) in patches {
        let in_arc = lowered.csr.in_arcs[k];
        let m = in_arc.map as usize;
        let range = lowered.csr.map_ptr[m] as usize..lowered.csr.map_ptr[m + 1] as usize;
        lowered.csr.maps.to_mut()[range].copy_from_slice(recs);
        let arc = graph.arcs()[lowered.csr_arc_to_graph_arc[k] as usize];
        seeds.push(graph.topo_rank(arc.dst));
        backward_changed[in_arc.src as usize] = true;
    }
    Ok(())
}

fn arc_value_edits(
    graph: &TimingGraph,
    delta: &CornerDelta,
    resolved: &ResolvedAnnotations,
    lowered: &LoweredCorner<'static>,
    waves: &[u8],
) -> Vec<(u32, ArcValues)> {
    let csr = &lowered.csr;
    let mut edits = Vec::new();
    for &a in delta.entries.iter().flat_map(|e| &e.arcs) {
        let delays = resolved
            .arc(a)
            .expect("an arc of a validated entry is annotated");
        let dst = graph.topo_rank(graph.arcs()[a as usize].dst) as usize;
        for k in csr.in_ptr[dst] as usize..csr.in_ptr[dst + 1] as usize {
            if lowered.csr_arc_to_graph_arc[k] != a {
                continue;
            }
            let in_arc = csr.in_arcs[k];
            let cls = lowered.luts.classes[in_arc.class as usize];
            let source = waves[in_arc.src as usize];
            let mut values = lowered.arc_values[k];
            for ti in 0..2 {
                for to in 0..2 {
                    if !cls.allows(ti, to) {
                        continue;
                    }
                    for an in 0..2 {
                        if source & (1 << (ti * 2 + an)) == 0 {
                            continue;
                        }
                        let bound = An::ALL[an];
                        values.delay[(ti * 2 + to) * 2 + an] =
                            delays.delay(Tr::ALL[ti], Tr::ALL[to], bound)
                                * lowered.derates.for_bound(bound);
                    }
                }
            }
            edits.push((k as u32, values));
        }
    }
    edits
}
