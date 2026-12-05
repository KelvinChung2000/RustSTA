// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Command-stream compiler for `CONSTR v1` / [`Sdc`] against [`FrozenNetlist`] and corner
//! [`Library`] slices (owner: E2, then E12).

use std::collections::BTreeMap;

use rusteda_core::diag::{Diag, Location, Severity};
use rusteda_core::liberty::Direction;
use rusteda_core::netlist::FrozenNetlist;
use rusteda_formats::sdc::{
    Cmd, CmdKind, CmdStatus, EdgeScope, MinMaxScope, Obj, Sdc, SetupHoldScope, find_schema,
};

use super::compile_ext::{
    apply_scale, cmd_location, compile_other_cmd, early_late_indices, edge_indices, emit_d0011,
    emit_d0102_error, has_diag_at, min_max_indices, resolve_clock_list, upsert_pin_uncertainty,
    with_loc,
};
use super::generated::{PendingClock, clock_nodes, resolve_generated};
use super::index::{DesignIndex, find_cell_pin, find_lib_cell};
use super::model::{
    ClockLatencySpec, ClockLatencyTarget, CompileError, CompiledClock, CompiledClockGroups,
    CompiledConstraints, CompiledIoDelay, CornerLibs, DrivingCellSpec, InputTransitionSpec,
    InterClockUncertainty, NetLoadSpec, PortLoadSpec, ResolvedObj,
};
use super::query::{NameLookupHint, QueryContext, resolve_obj};
use super::units::resolve_units;
use crate::engine::prop::clocks::generated::WaveformSpec;
use crate::engine::types::{ClockId, NodeId, Tr};

/// The design-rule commands that the limit checks analyze (`STA-REQ-0805`); the others
/// (`set_min_capacitance`, `set_port_fanout_number`) stay recorded with `D0021`.
pub const ANALYZED_DRC_COMMANDS: [&str; 4] = [
    "set_max_transition",
    "set_max_capacitance",
    "set_max_fanout",
    "set_fanout_load",
];

/// Compiles `sdc` against `netlist` and `corners`, returning `Ok(CompiledConstraints)` when no
/// [`Severity::Error`] diagnostic is present, or `Err(CompileError)` otherwise.
pub fn compile_sdc(
    sdc: &Sdc,
    netlist: &FrozenNetlist,
    corners: &[CornerLibs<'_>],
) -> Result<CompiledConstraints, CompileError> {
    let out = compile_sdc_lenient(sdc, netlist, corners);
    if out.diags.iter().any(|d| d.severity == Severity::Error) {
        Err(CompileError {
            diags: out.diags.clone(),
            partial: Box::new(out),
        })
    } else {
        Ok(out)
    }
}

/// Compiles `sdc` against `netlist` and `corners`, returning the [`CompiledConstraints`] together
/// with all diagnostics (`CompiledConstraints::diags`) regardless of whether errors occurred.
#[must_use]
pub fn compile_sdc_lenient(
    sdc: &Sdc,
    netlist: &FrozenNetlist,
    corners: &[CornerLibs<'_>],
) -> CompiledConstraints {
    let mut index = DesignIndex::build(netlist, corners);
    let mut out = CompiledConstraints {
        sdc_units: sdc.units.clone(),
        sources: sdc.sources.clone(),
        diags: sdc.diags.clone(),
        ..CompiledConstraints::default()
    };

    // 1. Resolve per-corner units and check unit agreement (`STA-REQ-0018`, `D0103`).
    let (time_scale, cap_scale, _res_scale) = resolve_units(sdc, corners, &mut out);

    // 2. Check top-level `sdc.current_design` if no `CurrentDesign` command is in `sdc.cmds`.
    if let Some(cd) = &sdc.current_design
        && !sdc
            .cmds
            .iter()
            .any(|c| matches!(c.kind, CmdKind::CurrentDesign { .. }))
    {
        if cd != &index.top_name {
            out.diags.push(Diag::error(
                "D0104",
                format!(
                    "current_design '{cd}' does not match top module '{}'",
                    index.top_name
                ),
            ));
        } else {
            out.current_design = Some(cd.clone());
        }
    }

    // 3. Process commands in evaluation order.
    let mut exc_order = 0usize;
    let mut pending = BTreeMap::new();
    for cmd in &sdc.cmds {
        let loc = cmd_location(sdc, cmd);
        if matches!(cmd.kind, CmdKind::CreateGeneratedClock { .. }) {
            out.diags
                .retain(|d| !(d.code == "D0010" && d.location == loc));
        } else if let Some(schema) = find_schema(cmd.name()) {
            match schema.status {
                CmdStatus::Phase2b | CmdStatus::Unsupported => {
                    if !has_diag_at(&out.diags, "D0010", &loc) {
                        out.diags.push(with_loc(
                            Diag::error(
                                "D0010",
                                format!("command '{}' is not supported in Phase 2a", cmd.name()),
                            ),
                            &loc,
                        ));
                    }
                    continue;
                }
                // The limit checks analyze these design rules (`STA-REQ-0805`): the `D0021` of
                // the import, which says they are only recorded, does not apply to this analysis.
                CmdStatus::RecordedDrc if ANALYZED_DRC_COMMANDS.contains(&cmd.name()) => {
                    out.diags
                        .retain(|d| !(d.code == "D0021" && d.location == loc));
                }
                CmdStatus::RecordedDrc => {
                    if !has_diag_at(&out.diags, "D0021", &loc) {
                        out.diags.push(with_loc(
                            Diag::warning(
                                "D0021",
                                format!(
                                    "design-rule command '{}' is recorded (drc_status: unchecked)",
                                    cmd.name()
                                ),
                            ),
                            &loc,
                        ));
                    }
                }
                CmdStatus::RecordedNoTimingEffect => {
                    if !has_diag_at(&out.diags, "D0020", &loc) {
                        out.diags.push(with_loc(
                            Diag::note(
                                "D0020",
                                format!(
                                    "synthesis command '{}' is recorded with no STA timing effect",
                                    cmd.name()
                                ),
                            ),
                            &loc,
                        ));
                    }
                }
                CmdStatus::Interpreted => {}
            }
        }

        compile_one_cmd(
            cmd,
            &loc,
            &mut index,
            corners,
            time_scale,
            cap_scale,
            &mut exc_order,
            &mut pending,
            &mut out,
        );
    }

    if let Err(diag) = resolve_generated(&pending, netlist, corners, &index, &mut out) {
        out.diags.push(diag);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn compile_one_cmd(
    cmd: &Cmd,
    loc: &Option<Location>,
    index: &mut DesignIndex,
    corners: &[CornerLibs<'_>],
    time_scale: f64,
    cap_scale: f64,
    exc_order: &mut usize,
    pending: &mut BTreeMap<ClockId, PendingClock>,
    out: &mut CompiledConstraints,
) {
    match &cmd.kind {
        CmdKind::CreateClock {
            name,
            period,
            waveform,
            add,
            comment,
            sources,
        } => {
            let period_ns = apply_scale(*period, time_scale);
            let waveform_ns = match waveform {
                Some([r, f]) => [apply_scale(*r, time_scale), apply_scale(*f, time_scale)],
                None => [0.0, period_ns / 2.0],
            };
            let src_nodes = sources.as_ref().map_or_else(Vec::new, |obj| {
                clock_nodes(obj, index, out, loc, cmd.name())
            });
            if let Some(id) = install_clock(out, index, name, src_nodes, *add, comment, loc, false)
            {
                out.clocks[id.index()].period_ns = period_ns;
                out.clocks[id.index()].waveform_ns = waveform_ns;
                pending.remove(&id);
            }
        }
        CmdKind::CreateGeneratedClock {
            name,
            source,
            master_clock,
            divide_by,
            multiply_by,
            duty_cycle,
            edges,
            edge_shift,
            invert,
            combinational,
            add,
            comment,
            objects,
        } => {
            let sources = clock_nodes(source, index, out, loc, cmd.name());
            let targets = clock_nodes(objects, index, out, loc, cmd.name());
            if sources.len() != 1 || targets.is_empty() {
                out.diags.push(with_loc(Diag::error("D0120",
                    "create_generated_clock requires one connected -source and at least one connected target"), loc));
                return;
            }
            if let Some(id) = install_clock(out, index, name, targets, *add, comment, loc, true) {
                pending.insert(
                    id,
                    PendingClock {
                        source: sources[0],
                        master: master_clock.clone(),
                        waveform: WaveformSpec {
                            divide_by: *divide_by,
                            multiply_by: *multiply_by,
                            duty_cycle: *duty_cycle,
                            edges: *edges,
                            edge_shift_ns: edge_shift
                                .map(|shifts| shifts.map(|t| apply_scale(t, time_scale))),
                            invert: *invert,
                            combinational: *combinational,
                        },
                    },
                );
            }
        }
        CmdKind::SetClockGroups {
            kind,
            name,
            allow_paths,
            comment,
            groups,
        } => {
            let mut resolved_groups = Vec::with_capacity(groups.len());
            for g in groups {
                let qctx = QueryContext {
                    index,
                    clocks: &out.clocks,
                    hint: NameLookupHint::Clocks,
                    exclude_clocks_on_all_inputs: false,
                    location: loc.clone(),
                };
                let objs = resolve_obj(g, &qctx, &mut out.diags);
                let mut cids = Vec::new();
                for o in objs {
                    match o {
                        ResolvedObj::Clock(cid) => {
                            if !cids.contains(&cid) {
                                cids.push(cid);
                            }
                        }
                        other => {
                            emit_d0102_error(
                                &mut out.diags,
                                loc,
                                "set_clock_groups",
                                "clock",
                                &other,
                            );
                        }
                    }
                }
                resolved_groups.push(cids);
            }
            if *allow_paths {
                out.diags.push(with_loc(
                    Diag::note(
                        "D0114",
                        "'set_clock_groups -allow_paths' separates no clocks in static timing analysis",
                    ),
                    loc,
                ));
            }
            out.clock_groups.push(CompiledClockGroups {
                kind: *kind,
                name: name.clone(),
                allow_paths: *allow_paths,
                comment: comment.clone(),
                groups: resolved_groups,
                location: loc.clone(),
            });
        }
        CmdKind::SetClockUncertainty {
            uncertainty,
            setup_hold,
            from,
            to,
            objects,
        } => {
            let unc_ns = apply_scale(*uncertainty, time_scale);
            if let (Some(from_end), Some(to_end)) = (from, to) {
                let from_clks = resolve_clock_list(
                    &from_end.obj,
                    index,
                    &out.clocks,
                    loc,
                    "set_clock_uncertainty",
                    &mut out.diags,
                );
                let to_clks = resolve_clock_list(
                    &to_end.obj,
                    index,
                    &out.clocks,
                    loc,
                    "set_clock_uncertainty",
                    &mut out.diags,
                );
                for &fc in &from_clks {
                    for &tc in &to_clks {
                        if let Some(existing) = out.inter_clock_uncertainties.iter_mut().find(|u| {
                            u.from_clock == fc
                                && u.from_edge == from_end.edge
                                && u.to_clock == tc
                                && u.to_edge == to_end.edge
                                && u.setup_hold == *setup_hold
                        }) {
                            existing.uncertainty_ns = unc_ns;
                            existing.location = loc.clone();
                        } else {
                            out.inter_clock_uncertainties.push(InterClockUncertainty {
                                from_clock: fc,
                                from_edge: from_end.edge,
                                to_clock: tc,
                                to_edge: to_end.edge,
                                setup_hold: *setup_hold,
                                uncertainty_ns: unc_ns,
                                location: loc.clone(),
                            });
                        }
                    }
                }
            } else if let Some(obj) = objects {
                let qctx = QueryContext {
                    index,
                    clocks: &out.clocks,
                    hint: NameLookupHint::Clocks,
                    exclude_clocks_on_all_inputs: false,
                    location: loc.clone(),
                };
                let resolved = resolve_obj(obj, &qctx, &mut out.diags);
                let (do_setup, do_hold) = match setup_hold {
                    SetupHoldScope::Setup => (true, false),
                    SetupHoldScope::Hold => (false, true),
                    SetupHoldScope::Both => (true, true),
                };
                for r in resolved {
                    match r {
                        ResolvedObj::Clock(cid) => {
                            if let Some(ck) = out.clocks.get_mut(cid.0 as usize) {
                                if do_setup {
                                    ck.uncertainty_setup_ns = [unc_ns, unc_ns];
                                }
                                if do_hold {
                                    ck.uncertainty_hold_ns = [unc_ns, unc_ns];
                                }
                            }
                        }
                        ResolvedObj::Port(nid) => {
                            upsert_pin_uncertainty(
                                &mut out.pin_clock_uncertainties,
                                nid,
                                do_setup.then_some(unc_ns),
                                do_hold.then_some(unc_ns),
                            );
                        }
                        ResolvedObj::Pin(pr) => {
                            if let Some(nid) = pr.node {
                                upsert_pin_uncertainty(
                                    &mut out.pin_clock_uncertainties,
                                    nid,
                                    do_setup.then_some(unc_ns),
                                    do_hold.then_some(unc_ns),
                                );
                            }
                        }
                        other => {
                            emit_d0102_error(
                                &mut out.diags,
                                loc,
                                "set_clock_uncertainty",
                                "clock, port, or pin",
                                &other,
                            );
                        }
                    }
                }
            }
        }
        CmdKind::SetClockLatency {
            delay,
            source,
            edge,
            min_max,
            early_late,
            clock,
            objects,
        } => {
            let delay_ns = apply_scale(*delay, time_scale);
            let opt_clk = clock.as_ref().and_then(|cobj| {
                resolve_clock_list(
                    cobj,
                    index,
                    &out.clocks,
                    loc,
                    "set_clock_latency",
                    &mut out.diags,
                )
                .into_iter()
                .next()
            });
            let qctx = QueryContext {
                index,
                clocks: &out.clocks,
                hint: NameLookupHint::Clocks,
                exclude_clocks_on_all_inputs: false,
                location: loc.clone(),
            };
            let resolved = resolve_obj(objects, &qctx, &mut out.diags);
            let ans = min_max_indices(*min_max);
            let trs = edge_indices(*edge);
            let els = early_late_indices(*early_late);
            for r in resolved {
                match r {
                    ResolvedObj::Clock(cid) => {
                        if let Some(ck) = out.clocks.get_mut(cid.0 as usize) {
                            if *source {
                                for &el in &els {
                                    for &an in &ans {
                                        for &tr in &trs {
                                            ck.source_latency_ns[el][an][tr] = delay_ns;
                                        }
                                    }
                                }
                            } else {
                                for &an in &ans {
                                    for &tr in &trs {
                                        ck.network_latency_ns[an][tr] = delay_ns;
                                    }
                                }
                            }
                        }
                        out.clock_latencies.push(ClockLatencySpec {
                            target: ClockLatencyTarget::Clock(cid),
                            delay_ns,
                            source: *source,
                            edge: *edge,
                            min_max: *min_max,
                            early_late: *early_late,
                            clock: opt_clk.or(Some(cid)),
                            location: loc.clone(),
                        });
                    }
                    ResolvedObj::Port(nid) => {
                        if *source
                            && let Some(cid) = opt_clk
                            && let Some(ck) = out.clocks.get_mut(cid.0 as usize)
                        {
                            for &el in &els {
                                for &an in &ans {
                                    for &tr in &trs {
                                        ck.source_latency_ns[el][an][tr] = delay_ns;
                                    }
                                }
                            }
                        }
                        out.clock_latencies.push(ClockLatencySpec {
                            target: ClockLatencyTarget::Node(nid),
                            delay_ns,
                            source: *source,
                            edge: *edge,
                            min_max: *min_max,
                            early_late: *early_late,
                            clock: opt_clk,
                            location: loc.clone(),
                        });
                    }
                    ResolvedObj::Pin(pr) => {
                        if let Some(nid) = pr.node {
                            out.clock_latencies.push(ClockLatencySpec {
                                target: ClockLatencyTarget::Node(nid),
                                delay_ns,
                                source: *source,
                                edge: *edge,
                                min_max: *min_max,
                                early_late: *early_late,
                                clock: opt_clk,
                                location: loc.clone(),
                            });
                        }
                    }
                    other => {
                        emit_d0102_error(
                            &mut out.diags,
                            loc,
                            "set_clock_latency",
                            "clock, port, or pin",
                            &other,
                        );
                    }
                }
            }
        }
        CmdKind::SetPropagatedClock { objects } | CmdKind::UnsetPropagatedClock { objects } => {
            let ids =
                resolve_clock_list(objects, index, &out.clocks, loc, cmd.name(), &mut out.diags);
            for id in ids {
                out.clocks[id.index()].propagated =
                    matches!(cmd.kind, CmdKind::SetPropagatedClock { .. });
            }
        }
        CmdKind::SetClockTransition {
            transition,
            edge,
            min_max,
            clocks,
        } => {
            let tr_ns = apply_scale(*transition, time_scale);
            let cids = resolve_clock_list(
                clocks,
                index,
                &out.clocks,
                loc,
                "set_clock_transition",
                &mut out.diags,
            );
            let ans = min_max_indices(*min_max);
            let trs = edge_indices(*edge);
            for cid in cids {
                if let Some(ck) = out.clocks.get_mut(cid.0 as usize) {
                    for &an in &ans {
                        for &tr in &trs {
                            ck.transition_ns[an][tr] = tr_ns;
                        }
                    }
                }
            }
        }
        CmdKind::SetInputDelay {
            delay,
            clock,
            clock_fall,
            level_sensitive,
            edge,
            min_max,
            add_delay,
            network_latency_included,
            source_latency_included,
            reference_pin,
            ports_or_pins,
        } => {
            compile_io_delay(
                true,
                *delay,
                clock.as_ref(),
                *clock_fall,
                *level_sensitive,
                *edge,
                *min_max,
                *add_delay,
                *network_latency_included,
                *source_latency_included,
                reference_pin.as_ref(),
                ports_or_pins,
                loc,
                index,
                time_scale,
                out,
            );
        }
        CmdKind::SetOutputDelay {
            delay,
            clock,
            clock_fall,
            level_sensitive,
            edge,
            min_max,
            add_delay,
            network_latency_included,
            source_latency_included,
            reference_pin,
            ports_or_pins,
        } => {
            compile_io_delay(
                false,
                *delay,
                clock.as_ref(),
                *clock_fall,
                *level_sensitive,
                *edge,
                *min_max,
                *add_delay,
                *network_latency_included,
                *source_latency_included,
                reference_pin.as_ref(),
                ports_or_pins,
                loc,
                index,
                time_scale,
                out,
            );
        }
        CmdKind::SetInputTransition {
            transition,
            edge,
            min_max,
            clock,
            clock_fall,
            ports,
        } => {
            let slew_ns = apply_scale(*transition, time_scale);
            let opt_clk = clock.as_ref().and_then(|cobj| {
                resolve_clock_list(
                    cobj,
                    index,
                    &out.clocks,
                    loc,
                    "set_input_transition",
                    &mut out.diags,
                )
                .into_iter()
                .next()
            });
            let qctx = QueryContext {
                index,
                clocks: &out.clocks,
                hint: NameLookupHint::Ports,
                exclude_clocks_on_all_inputs: true,
                location: loc.clone(),
            };
            let resolved = resolve_obj(ports, &qctx, &mut out.diags);
            let ans = min_max_indices(*min_max);
            let trs = edge_indices(*edge);
            for r in resolved {
                match r {
                    ResolvedObj::Port(nid) => {
                        let pb = &index.port_bits[nid.0 as usize];
                        if !pb.is_input() {
                            emit_d0102_error(
                                &mut out.diags,
                                loc,
                                "set_input_transition",
                                "input or inout port",
                                &ResolvedObj::Port(nid),
                            );
                            continue;
                        }
                        let entry = out.input_transitions.entry(nid).or_insert_with(|| {
                            InputTransitionSpec {
                                port: nid,
                                slew_ns: [[None; 2]; 2],
                                clock: opt_clk,
                                clock_fall: *clock_fall,
                                location: loc.clone(),
                            }
                        });
                        for &an in &ans {
                            for &tr in &trs {
                                entry.slew_ns[an][tr] = Some(slew_ns);
                            }
                        }
                        entry.clock = opt_clk;
                        entry.clock_fall = *clock_fall;
                        entry.location = loc.clone();
                    }
                    other => {
                        emit_d0102_error(
                            &mut out.diags,
                            loc,
                            "set_input_transition",
                            "input port",
                            &other,
                        );
                    }
                }
            }
        }
        CmdKind::SetDrivingCell {
            lib_cell,
            library,
            pin,
            from_pin,
            edge,
            min_max,
            input_transition_rise,
            input_transition_fall,
            multiply_by,
            dont_scale,
            no_design_rule,
            clock,
            clock_fall,
            ports,
        } => {
            let opt_clk = clock.as_ref().and_then(|cobj| {
                resolve_clock_list(
                    cobj,
                    index,
                    &out.clocks,
                    loc,
                    "set_driving_cell",
                    &mut out.diags,
                )
                .into_iter()
                .next()
            });

            let has_libs = corners.iter().any(|c| !c.libs.is_empty());
            let mut resolved_out_pin = pin.clone().unwrap_or_default();
            if has_libs {
                let found = corners
                    .iter()
                    .flat_map(|c| c.libs.iter())
                    .find_map(|l| {
                        find_lib_cell(std::slice::from_ref(l), library.as_deref(), lib_cell)
                    })
                    .or_else(|| {
                        corners
                            .iter()
                            .flat_map(|c| c.libs.iter())
                            .find_map(|l| find_lib_cell(std::slice::from_ref(l), None, lib_cell))
                    });
                match found {
                    Some((_, cell_def)) => {
                        if let Some(pin_name) = pin {
                            if find_cell_pin(cell_def, pin_name).is_none() {
                                out.diags.push(with_loc(
                                    Diag::error(
                                        "D0101",
                                        format!(
                                            "set_driving_cell: cell '{lib_cell}' has no pin '{pin_name}'"
                                        ),
                                    ),
                                    loc,
                                ));
                            }
                        } else if let Some(out_p) = cell_def
                            .pins
                            .iter()
                            .find(|p| matches!(p.direction, Direction::Output | Direction::Inout))
                        {
                            resolved_out_pin = out_p.name.clone();
                        }
                        if let Some(fp) = from_pin
                            && find_cell_pin(cell_def, fp).is_none()
                        {
                            out.diags.push(with_loc(
                                Diag::error(
                                    "D0101",
                                    format!(
                                        "set_driving_cell: cell '{lib_cell}' has no -from_pin '{fp}'"
                                    ),
                                ),
                                loc,
                            ));
                        }
                    }
                    None => {
                        out.diags.push(with_loc(
                            Diag::error(
                                "D0101",
                                format!(
                                    "set_driving_cell: library cell '{lib_cell}' was not found"
                                ),
                            ),
                            loc,
                        ));
                    }
                }
            }

            let in_tr_rise_ns = input_transition_rise.map(|v| apply_scale(v, time_scale));
            let in_tr_fall_ns = input_transition_fall.map(|v| apply_scale(v, time_scale));
            let qctx = QueryContext {
                index,
                clocks: &out.clocks,
                hint: NameLookupHint::Ports,
                exclude_clocks_on_all_inputs: true,
                location: loc.clone(),
            };
            let resolved = resolve_obj(ports, &qctx, &mut out.diags);
            for r in resolved {
                match r {
                    ResolvedObj::Port(nid) => {
                        let pb = &index.port_bits[nid.0 as usize];
                        if !pb.is_input() {
                            emit_d0102_error(
                                &mut out.diags,
                                loc,
                                "set_driving_cell",
                                "input or inout port",
                                &ResolvedObj::Port(nid),
                            );
                            continue;
                        }
                        out.driving_cells
                            .entry(nid)
                            .or_default()
                            .push(DrivingCellSpec {
                                port: nid,
                                lib_cell: lib_cell.clone(),
                                library: library.clone(),
                                pin: resolved_out_pin.clone(),
                                from_pin: from_pin.clone(),
                                edge: *edge,
                                min_max: *min_max,
                                input_transition_rise_ns: in_tr_rise_ns,
                                input_transition_fall_ns: in_tr_fall_ns,
                                multiply_by: *multiply_by,
                                dont_scale: *dont_scale,
                                no_design_rule: *no_design_rule,
                                clock: opt_clk,
                                clock_fall: *clock_fall,
                                location: loc.clone(),
                            });
                    }
                    other => {
                        emit_d0102_error(
                            &mut out.diags,
                            loc,
                            "set_driving_cell",
                            "input port",
                            &other,
                        );
                    }
                }
            }
        }
        CmdKind::SetLoad {
            value,
            pin_load,
            wire_load,
            subtract_pin_load,
            min_max,
            objects,
        } => {
            let load_pf = apply_scale(*value, cap_scale);
            let qctx = QueryContext {
                index,
                clocks: &out.clocks,
                hint: NameLookupHint::PortsOrNets,
                exclude_clocks_on_all_inputs: false,
                location: loc.clone(),
            };
            let resolved = resolve_obj(objects, &qctx, &mut out.diags);
            let ans = min_max_indices(*min_max);
            for r in resolved {
                match r {
                    ResolvedObj::Port(nid) => {
                        let entry = out.port_loads.entry(nid).or_insert_with(|| PortLoadSpec {
                            port: nid,
                            load_pf: [load_pf, load_pf],
                            pin_load: *pin_load,
                            wire_load: *wire_load,
                            subtract_pin_load: *subtract_pin_load,
                            location: loc.clone(),
                        });
                        for &an in &ans {
                            entry.load_pf[an] = load_pf;
                        }
                        entry.pin_load = *pin_load;
                        entry.wire_load = *wire_load;
                        entry.subtract_pin_load = *subtract_pin_load;
                        entry.location = loc.clone();
                    }
                    ResolvedObj::Net(nr) => {
                        let entry = out.net_loads.entry(nr).or_insert_with(|| NetLoadSpec {
                            net: nr,
                            load_pf: [load_pf, load_pf],
                            pin_load: *pin_load,
                            wire_load: *wire_load,
                            subtract_pin_load: *subtract_pin_load,
                            location: loc.clone(),
                        });
                        for &an in &ans {
                            entry.load_pf[an] = load_pf;
                        }
                        entry.pin_load = *pin_load;
                        entry.wire_load = *wire_load;
                        entry.subtract_pin_load = *subtract_pin_load;
                        entry.location = loc.clone();
                    }
                    other => {
                        emit_d0102_error(&mut out.diags, loc, "set_load", "port or net", &other);
                    }
                }
            }
        }
        _ => compile_other_cmd(
            cmd, loc, index, corners, time_scale, cap_scale, exc_order, out,
        ),
    }
}

fn install_clock(
    out: &mut CompiledConstraints,
    index: &mut DesignIndex,
    name: &Option<String>,
    mut sources: Vec<NodeId>,
    add: bool,
    comment: &Option<String>,
    loc: &Option<Location>,
    generated: bool,
) -> Option<ClockId> {
    let name = name
        .clone()
        .or_else(|| sources.first().map(|&s| index.node_name(s).to_string()))?;
    for existing in &mut out.clocks {
        if !add && existing.name != name {
            existing.sources.retain(|s| !sources.contains(s));
        }
    }
    let id = if let Some(existing) = out.clocks.iter_mut().find(|c| c.name == name) {
        existing.generated = generated;
        existing.add = add;
        existing.comment = comment.clone();
        existing.location = loc.clone();
        if add {
            sources.retain(|s| !existing.sources.contains(s));
            existing.sources.extend(sources);
        } else {
            existing.sources = sources;
        }
        existing.id
    } else {
        let id = ClockId(out.clocks.len() as u32);
        out.clocks.push(CompiledClock {
            generated,
            propagated: false,
            id,
            name,
            period_ns: 0.0,
            waveform_ns: [0.0; 2],
            sources,
            add,
            comment: comment.clone(),
            network_latency_ns: [[0.0; 2]; 2],
            source_latency_ns: [[[0.0; 2]; 2]; 2],
            transition_ns: [[0.0; 2]; 2],
            uncertainty_setup_ns: [0.0; 2],
            uncertainty_hold_ns: [0.0; 2],
            location: loc.clone(),
        });
        id
    };
    let all_sources: Vec<NodeId> = out
        .clocks
        .iter()
        .flat_map(|c| c.sources.iter().copied())
        .collect();
    index.recompute_inferred_clock_gating(&all_sources);
    Some(id)
}

#[allow(clippy::too_many_arguments)]
fn compile_io_delay(
    is_input: bool,
    raw_delay: f64,
    clock_obj: Option<&Obj>,
    clock_fall: bool,
    level_sensitive: bool,
    edge: EdgeScope,
    min_max: MinMaxScope,
    add_delay: bool,
    network_latency_included: bool,
    source_latency_included: bool,
    reference_pin: Option<&Obj>,
    ports_or_pins: &Obj,
    loc: &Option<Location>,
    index: &DesignIndex,
    time_scale: f64,
    out: &mut CompiledConstraints,
) {
    let cmd_name = if is_input {
        "set_input_delay"
    } else {
        "set_output_delay"
    };
    if reference_pin.is_some() {
        emit_d0011(&mut out.diags, loc, cmd_name, "-reference_pin");
        return;
    }
    let delay_ns = apply_scale(raw_delay, time_scale);
    let opt_clk = clock_obj.and_then(|cobj| {
        let cids = resolve_clock_list(cobj, index, &out.clocks, loc, cmd_name, &mut out.diags);
        cids.into_iter().next()
    });
    if clock_obj.is_some() && opt_clk.is_none() {
        return;
    }
    let clock_edge = if clock_fall { Tr::Fall } else { Tr::Rise };
    let qctx = QueryContext {
        index,
        clocks: &out.clocks,
        hint: NameLookupHint::PortsOrPins,
        exclude_clocks_on_all_inputs: is_input,
        location: loc.clone(),
    };
    let resolved = resolve_obj(ports_or_pins, &qctx, &mut out.diags);
    let ans = min_max_indices(min_max);
    let trs = edge_indices(edge);

    let mut target_nodes = Vec::new();
    for r in resolved {
        match r {
            ResolvedObj::Port(nid) => {
                let pb = &index.port_bits[nid.0 as usize];
                let ok_dir = if is_input {
                    pb.is_input()
                } else {
                    pb.is_output()
                };
                if !ok_dir {
                    emit_d0102_error(
                        &mut out.diags,
                        loc,
                        cmd_name,
                        if is_input {
                            "input or inout port"
                        } else {
                            "output or inout port"
                        },
                        &ResolvedObj::Port(nid),
                    );
                    continue;
                }
                if !target_nodes.contains(&nid) {
                    target_nodes.push(nid);
                }
            }
            ResolvedObj::Pin(pr) => {
                if let Some(nid) = pr.node
                    && !target_nodes.contains(&nid)
                {
                    target_nodes.push(nid);
                }
            }
            other => {
                emit_d0102_error(&mut out.diags, loc, cmd_name, "port or pin", &other);
            }
        }
    }

    let list = if is_input {
        &mut out.input_delays
    } else {
        &mut out.output_delays
    };

    for nid in target_nodes {
        let pos = list
            .iter()
            .position(|d| d.node == nid && d.clock == opt_clk && d.clock_edge == clock_edge);
        let idx = match pos {
            Some(i) => i,
            None => {
                if !add_delay {
                    list.retain(|d| d.node != nid);
                }
                list.push(CompiledIoDelay {
                    node: nid,
                    clock: opt_clk,
                    clock_edge,
                    level_sensitive,
                    network_latency_included,
                    source_latency_included,
                    delay_ns: [[None; 2]; 2],
                    location: loc.clone(),
                });
                list.len() - 1
            }
        };
        let entry = &mut list[idx];
        entry.level_sensitive = level_sensitive;
        entry.network_latency_included = network_latency_included;
        entry.source_latency_included = source_latency_included;
        entry.location = loc.clone();
        for &an in &ans {
            for &tr in &trs {
                entry.delay_ns[an][tr] = Some(delay_ns);
            }
        }
    }
}
