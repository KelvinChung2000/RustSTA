// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

use std::collections::BTreeMap;

use rusteda_core::{
    diag::{Diag, Location},
    netlist::FrozenNetlist,
};
use rusteda_formats::sdc::Obj;

use super::{
    CompiledConstraints, CornerLibs, DesignIndex, ResolvedObj,
    compile_ext::{emit_d0102_error, resolve_clock_list, with_loc},
    query::{NameLookupHint, QueryContext, resolve_obj},
};
use crate::engine::{
    graph::{TimingGraph, constants::ConstantPropagation},
    input::NetlistView,
    prop::clocks::generated::{GeneratedClock, MAX_GENERATED_DEPTH, WaveformSpec},
    types::{ClockId, NodeId},
};

pub(super) struct PendingClock {
    pub source: NodeId,
    pub master: Option<Obj>,
    pub waveform: WaveformSpec,
}

pub(super) fn clock_nodes(
    obj: &Obj,
    index: &DesignIndex,
    constraints: &mut CompiledConstraints,
    loc: &Option<Location>,
    command: &str,
) -> Vec<NodeId> {
    let qctx = QueryContext {
        index,
        clocks: &constraints.clocks,
        hint: NameLookupHint::PortsOrPins,
        exclude_clocks_on_all_inputs: false,
        location: loc.clone(),
    };
    let mut nodes = Vec::new();
    for resolved in resolve_obj(obj, &qctx, &mut constraints.diags) {
        let node = match resolved {
            ResolvedObj::Port(node) => Some(node),
            ResolvedObj::Pin(pin) => pin.node,
            other => {
                emit_d0102_error(&mut constraints.diags, loc, command, "port or pin", &other);
                None
            }
        };
        if let Some(node) = node
            && !nodes.contains(&node)
        {
            nodes.push(node);
        }
    }
    nodes
}

pub(super) fn resolve_generated(
    pending: &BTreeMap<ClockId, PendingClock>,
    netlist: &FrozenNetlist<'_>,
    corners: &[CornerLibs<'_>],
    index: &DesignIndex,
    out: &mut CompiledConstraints,
) -> Result<(), Diag> {
    if pending.is_empty() {
        return Ok(());
    }
    let libs = corners.first().map_or(&[][..], |c| c.libs);
    let view = NetlistView::with_corners(netlist, &[libs])
        .map_err(|e| Diag::error(e.code(), e.to_string()))?;
    let mut graph =
        TimingGraph::build(&view, libs).map_err(|e| Diag::error(e.code(), e.to_string()))?;
    ConstantPropagation::apply(&view, libs, Some(out), &mut graph);

    // Search backwards from each source until a defined clock boundary. A generated
    // clock on that source pin is eligible, except for the definition being resolved.
    let mut roots = vec![Vec::new(); graph.num_nodes()];
    for clock in &out.clocks {
        for &root in &clock.sources {
            roots[root.index()].push(clock.id);
        }
    }
    let work = (pending.len() as u64)
        .saturating_mul(graph.num_nodes().saturating_add(graph.arcs().len()) as u64);
    if work > 100_000_000 {
        return Err(Diag::error(
            "D0121",
            "generated clock master search exceeds its work limit",
        ));
    }
    let mut masters = BTreeMap::new();
    for (&cid, spec) in pending {
        let ck = &out.clocks[cid.index()];
        let loc = ck.location.clone();
        let candidates = if let Some(master) = &spec.master {
            resolve_clock_list(
                master,
                index,
                &out.clocks,
                &loc,
                "create_generated_clock",
                &mut out.diags,
            )
        } else {
            upstream_clocks(&graph, &roots, spec.source, cid)
        };
        if let [master] = candidates.as_slice() {
            masters.insert(cid, *master);
        } else {
            return Err(with_loc(
                Diag::error(
                    "D0120",
                    format!(
                        "generated clock '{}' requires exactly one master at '{}'; found {}",
                        ck.name,
                        index.node_name(spec.source),
                        candidates.len()
                    ),
                ),
                &loc,
            ));
        }
    }

    let mut depths = vec![0; out.clocks.len()];
    for &cid in pending.keys() {
        let mut chain = Vec::new();
        let mut next = cid;
        while let Some(&master) = masters.get(&next) {
            if out.generated_clocks.get(next).is_some() {
                break;
            }
            if chain.contains(&next) || chain.len() == MAX_GENERATED_DEPTH {
                return Err(with_loc(
                    Diag::error(
                        "D0121",
                        format!(
                            "cyclic or over-depth generated clock chain at '{}'",
                            out.clocks[next.index()].name
                        ),
                    ),
                    &out.clocks[next.index()].location,
                ));
            }
            chain.push(next);
            next = master;
        }
        while let Some(id) = chain.pop() {
            let spec = &pending[&id];
            let master = masters[&id];
            depths[id.index()] = depths[master.index()] + 1;
            if depths[id.index()] > MAX_GENERATED_DEPTH {
                return Err(with_loc(
                    Diag::error(
                        "D0121",
                        format!(
                            "generated clock chain exceeds {MAX_GENERATED_DEPTH} at '{}'",
                            out.clocks[id.index()].name
                        ),
                    ),
                    &out.clocks[id.index()].location,
                ));
            }
            let (period_ns, waveform_ns, master_edges) = spec
                .waveform
                .derive(&out.clocks[master.index()])
                .map_err(|e| with_loc(e, &out.clocks[id.index()].location))?;
            let generated = &mut out.clocks[id.index()];
            generated.period_ns = period_ns;
            generated.waveform_ns = waveform_ns;
            out.generated_clocks.push(
                id,
                GeneratedClock {
                    master,
                    source: spec.source,
                    master_edges,
                    combinational: spec.waveform.combinational,
                },
            );
        }
    }
    Ok(())
}

fn upstream_clocks(
    graph: &TimingGraph,
    roots: &[Vec<ClockId>],
    source: NodeId,
    current: ClockId,
) -> Vec<ClockId> {
    let mut seen = vec![false; graph.num_nodes()];
    let mut stack = vec![source];
    let mut result = Vec::new();
    seen[source.index()] = true;
    while let Some(pin) = stack.pop() {
        let here = &roots[pin.index()];
        if here.iter().any(|&id| id != current) {
            result.extend(here.iter().copied().filter(|&id| id != current));
            continue;
        }
        for &arc in graph.incoming(pin) {
            let arc = graph.arcs()[arc as usize];
            if !arc.kind.is_latch_data() && !std::mem::replace(&mut seen[arc.src.index()], true) {
                stack.push(arc.src);
            }
        }
    }
    result.sort_unstable();
    result.dedup();
    result
}
