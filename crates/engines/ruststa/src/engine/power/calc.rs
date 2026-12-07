// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Per-instance energy, capacitive switching and leakage, using corner-specific timing data.

use std::collections::BTreeMap;

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use rusteda_core::liberty::{Cell, Direction, Func, Library, Pin, Table, TimingSense};

use crate::engine::analysis::{CornerAnalysis, EngineAnalysis};
use crate::engine::input::netview::{NetTarget, NetlistView};
use crate::engine::types::{An, Tr};

use super::activity::{CellLogic, Instance, State, bind_nodes, propagate};
use super::lib_extra::{ExtraCell, ExtraLibrary};
use super::logic::{Expr, sensitivity};
use super::stream::hierarchy_separators;
use super::{
    Activity, CornerPowerReport, GroupPowerSummary, HierarchyPower, InstancePower, NetRow, NodeId,
    Power, PowerError, PowerGroup, PowerOptions,
};

const PF: f64 = 1e-12;
const NS: f64 = 1e-9;
const NW: f64 = 1e-9;

pub(super) struct SharedActivity {
    time_unit_ns: f64,
    state: State,
}

pub(super) fn prepare_activity(
    analysis: &EngineAnalysis<'_>,
    libs: &[Library],
    measured: &BTreeMap<NetRow, Activity>,
    options: &PowerOptions,
) -> Result<SharedActivity, PowerError> {
    let view = &analysis.netview;
    let mut by_name = FxHashMap::default();
    for lib in libs {
        for cell in &lib.cells {
            by_name.entry(cell.name.as_str()).or_insert((lib, cell));
        }
    }
    let logic: Vec<_> = (0..view.num_cells())
        .map(|row| {
            let (_, cell) = by_name[view.cell_name(row as u32)];
            CellLogic::new(view, row as u32, cell)
        })
        .collect();
    let lib = &libs[0];
    let time_unit_ns = positive_or(lib.time_unit_ns, lib.units.time.scale);
    let state = propagate(
        view,
        &logic,
        &analysis.constraints,
        measured,
        time_unit_ns,
        options,
    )?;
    Ok(SharedActivity {
        time_unit_ns,
        state,
    })
}

pub(super) fn corner(
    analysis: &EngineAnalysis<'_>,
    timing: &CornerAnalysis,
    libs: &[Library],
    extras: &BTreeMap<String, ExtraLibrary>,
    measured: &BTreeMap<NetRow, Activity>,
    shared: Option<&SharedActivity>,
    options: &PowerOptions,
) -> Result<CornerPowerReport, PowerError> {
    let view = &analysis.netview;
    let mut by_name = FxHashMap::default();
    for lib in libs {
        for cell in &lib.cells {
            by_name.entry(cell.name.as_str()).or_insert((lib, cell));
        }
    }
    let models: Vec<_> = (0..view.num_cells())
        .map(|row| {
            let (lib, cell) = by_name[view.cell_name(row as u32)];
            (lib, cell, extras.get(&lib.name))
        })
        .collect();
    let logic: Vec<_> = models
        .iter()
        .enumerate()
        .map(|(row, &(_, cell, _))| CellLogic::new(view, row as u32, cell))
        .collect();
    let power: Vec<_> = models
        .iter()
        .zip(&logic)
        .map(|(&(lib, cell, extra), logic)| PowerModel::new(lib, cell, extra, logic))
        .collect();
    let lib = &libs[0];
    let time_unit_ns = positive_or(lib.time_unit_ns, lib.units.time.scale);
    let owned_state;
    let state = if let Some(s) = shared.filter(|s| (s.time_unit_ns - time_unit_ns).abs() <= 1e-12) {
        &s.state
    } else {
        owned_state = propagate(
            view,
            &logic,
            &analysis.constraints,
            measured,
            time_unit_ns,
            options,
        )?;
        &owned_state
    };
    let caps = canonical_loads(view, timing);
    let calculator = Calculator {
        timing,
        caps: &caps,
    };
    let mut instances: Vec<InstancePower> = view
        .frozen()
        .instances
        .par_iter()
        .enumerate()
        .map_init(
            || (Vec::new(), Vec::new()),
            |(nodes, scratch), (row, instance)| {
                let cell = instance.cell as usize;
                let model = &power[cell];
                bind_nodes(view, row as u32, logic[cell].pins.len(), nodes);
                let instance = Instance {
                    view,
                    logic: &logic[cell],
                    nodes,
                    state,
                };
                let row_power = calculator.instance(&instance, model, scratch);
                let name = view.instance_name(row as u32);
                if !row_power.values().iter().all(|value| value.is_finite()) {
                    return Err(PowerError::input(format!(
                        "non-finite power for instance {name}"
                    )));
                }
                let group = power_group(model.cell, &instance, timing);
                Ok(InstancePower {
                    name: name.to_owned(),
                    cell: model.cell.name.clone(),
                    group,
                    power: row_power,
                })
            },
        )
        .collect::<Result<Vec<_>, PowerError>>()?;
    instances.par_sort_unstable_by(|a, b| a.name.cmp(&b.name));

    let mut groups = GroupPowerSummary::default();
    let mut hierarchy: BTreeMap<&str, HierarchyPower> = BTreeMap::new();
    for instance in &instances {
        groups.add(instance.group, instance.power);
        if options.hierarchy {
            for (depth, end) in hierarchy_separators(&instance.name).enumerate() {
                if depth >= options.limits.max_scope_depth {
                    return Err(PowerError::Limit("report hierarchy depth"));
                }
                let name = &instance.name[..end];
                let row = hierarchy.entry(name).or_insert_with(|| HierarchyPower {
                    name: name.to_owned(),
                    instance_count: 0,
                    groups: GroupPowerSummary::default(),
                });
                row.instance_count += 1;
                row.groups.add(instance.group, instance.power);
                if hierarchy.len() > options.limits.max_instances {
                    return Err(PowerError::Limit("report hierarchy row count"));
                }
            }
        }
    }
    let total = groups.total;
    if !total.values().iter().all(|value| value.is_finite()) {
        return Err(PowerError::input("non-finite corner power"));
    }
    let voltage = nominal_voltage(lib, extras.get(&lib.name));
    if !voltage.is_finite() || voltage < 0.0 {
        return Err(PowerError::input("invalid corner nominal voltage"));
    }
    Ok(CornerPowerReport {
        corner: timing.corner_name.clone(),
        nominal_voltage_v: voltage,
        total_internal_w: total.internal_w,
        total_switching_w: total.switching_w,
        total_leakage_w: total.leakage_w,
        total_power_w: total.total_w,
        groups,
        hierarchy: hierarchy.into_values().collect(),
        instances,
        unsettled_feedback: state.unsettled_feedback,
    })
}

fn canonical_loads(view: &NetlistView<'_>, timing: &CornerAnalysis) -> Vec<f64> {
    // Loads are computed per raw net by timing. Accumulate all aliases before taking the
    // maximum of the late rise and fall capacitances for the electrical net.
    let mut caps = vec![[0.0_f64; 2]; view.num_nets()];
    for index in 0..view.num_nets() {
        let raw = NetRow(index as u32);
        if let NetTarget::Net(net) = view.resolve_net(raw) {
            for tr in Tr::ALL {
                caps[net.index()][tr.index()] += timing.net_cap(raw, tr, An::Late);
            }
        }
    }
    caps.into_iter().map(|cap| cap[0].max(cap[1])).collect()
}

fn power_group(cell: &Cell, instance: &Instance<'_>, timing: &CornerAnalysis) -> PowerGroup {
    if cell.pad_cell {
        PowerGroup::Pad
    } else if cell.is_macro_cell {
        PowerGroup::Macro
    } else if cell.is_clock_gating || instance.logic.pins.iter().any(|pin| pin.clock_gate_out_pin) {
        PowerGroup::Clock
    } else if !cell.sequentials.is_empty() || cell.has_statetable {
        PowerGroup::Sequential
    } else if instance
        .logic
        .pins
        .iter()
        .zip(instance.nodes)
        .any(|(pin, node)| {
            matches!(pin.direction, Direction::Output | Direction::Inout)
                && node.is_some_and(|node| !timing.clock_model.node_clocks(node).is_empty())
        })
    {
        PowerGroup::Clock
    } else {
        PowerGroup::Combinational
    }
}

#[derive(Debug)]
struct InternalArc<'a> {
    related: Option<&'a str>,
    related_output: Option<&'a str>,
    weight: Option<Expr>,
    sense: Option<TimingSense>,
    rail: usize,
    tables: [Option<&'a Table>; 2],
}

#[derive(Debug)]
struct PinModel<'a> {
    supply_v: f64,
    rail_count: usize,
    arcs: Vec<InternalArc<'a>>,
}

impl<'a> PinModel<'a> {
    fn new(model: &PowerModel<'a>, pin: &'a Pin, extra: Option<&'a ExtraCell>) -> Self {
        let mut rails = BTreeMap::new();
        let mut arcs = Vec::new();
        let mut append = |related, related_output, when, rail, rise, fall| {
            let next_rail = rails.len();
            let rail = *rails.entry(rail).or_insert(next_rail);
            arcs.push(InternalArc {
                related,
                related_output,
                weight: weight(pin, related, when),
                sense: related.and_then(|name| related_sense(pin, name)),
                rail,
                tables: [rise, fall],
            });
        };
        if let Some(raw) = extra.and_then(|cell| cell.pins.get(&pin.name)) {
            for entry in raw {
                let rise = entry.rise.as_ref().or(entry.both.as_ref());
                let fall = entry.fall.as_ref().or(entry.both.as_ref());
                for related in related_pins(entry.related.as_deref()) {
                    append(
                        related,
                        entry.related_output.as_deref(),
                        entry.when.as_ref(),
                        entry.rail.as_deref(),
                        rise,
                        fall,
                    );
                }
            }
        } else {
            for entry in &pin.internal_power {
                for related in related_pins(entry.related_pin.as_deref()) {
                    append(
                        related,
                        None,
                        None,
                        None,
                        entry.rise_power.as_ref(),
                        entry.fall_power.as_ref(),
                    );
                }
            }
        }
        Self {
            supply_v: supply_voltage(model.lib, model.cell, pin, model.extra),
            rail_count: rails.len(),
            arcs,
        }
    }
}

fn related_pins(related: Option<&str>) -> impl Iterator<Item = Option<&str>> {
    let related = related.filter(|name| !name.trim().is_empty());
    related
        .into_iter()
        .flat_map(str::split_ascii_whitespace)
        .map(Some)
        .chain(related.is_none().then_some(None))
}

fn weight(pin: &Pin, related: Option<&str>, when: Option<&Func>) -> Option<Expr> {
    let difference = related
        .filter(|_| matches!(pin.direction, Direction::Output | Direction::Inout))
        .and_then(|name| {
            let function = pin.function.as_ref()?;
            function
                .vars()
                .iter()
                .any(|var| var == name)
                .then(|| sensitivity(function, name))
        });
    match (difference, when) {
        (Some(difference), Some(when)) => Some(Expr::new(&Func::And(
            Box::new(difference),
            Box::new(when.clone()),
        ))),
        (Some(difference), None) => Some(Expr::new(&difference)),
        (None, when) => when.map(Expr::new),
    }
}

fn related_sense(pin: &Pin, related: &str) -> Option<TimingSense> {
    let mut senses = pin
        .arcs
        .iter()
        .filter(|arc| arc.related_pin == related)
        .filter_map(|arc| arc.sense());
    let first = senses.next()?;
    if senses.all(|sense| sense == first) {
        Some(first)
    } else {
        Some(TimingSense::NonUnate)
    }
}

#[derive(Debug)]
struct LeakageArc {
    when: Expr,
    rail: usize,
    value: f64,
}

#[derive(Debug)]
struct PowerModel<'a> {
    lib: &'a Library,
    cell: &'a Cell,
    extra: Option<&'a ExtraLibrary>,
    pins: Vec<PinModel<'a>>,
    energy_j: f64,
    time_unit_ns: f64,
    cap_unit_pf: f64,
    leakage: Vec<LeakageArc>,
    leakage_rails: usize,
    fallback_leakage: f64,
}

impl<'a> PowerModel<'a> {
    fn new(
        lib: &'a Library,
        cell: &'a Cell,
        extra: Option<&'a ExtraLibrary>,
        logic: &CellLogic<'a>,
    ) -> Self {
        let raw = extra.and_then(|lib| lib.cells.get(&cell.name));
        let mut rails = BTreeMap::new();
        let mut leakage = Vec::new();
        let mut unconditional = None;
        for entry in raw.into_iter().flat_map(|cell| &cell.leakage) {
            if let Some(when) = &entry.when {
                let next_rail = rails.len();
                let rail = *rails.entry(entry.rail.as_deref()).or_insert(next_rail);
                leakage.push(LeakageArc {
                    when: Expr::new(when),
                    rail,
                    value: entry.value,
                });
            } else {
                *unconditional.get_or_insert(0.0) += entry.value;
            }
        }
        let unconditional = if leakage.is_empty() {
            unconditional
        } else {
            None
        };
        let fallback_leakage = raw
            .and_then(|cell| cell.cell_leakage)
            .or(cell.leakage_power)
            .or(unconditional)
            .or(extra.and_then(|lib| lib.default_leakage))
            .unwrap_or(0.0);
        let time_unit_ns = positive_or(lib.time_unit_ns, lib.units.time.scale);
        let cap_unit_pf = positive_or(lib.cap_unit_pf, lib.units.capacitance.scale);
        let energy_j = extra.and_then(|lib| lib.power_unit_w).map_or_else(
            // Liberty's default internal energy unit is C_unit * V_unit^2. The nominal
            // supply participates only in capacitive switching, without rescaling these LUTs.
            || cap_unit_pf * PF * lib.units.voltage.scale.powi(2),
            |power_unit| time_unit_ns * NS * power_unit,
        );
        let mut model = Self {
            lib,
            cell,
            extra,
            pins: Vec::new(),
            energy_j,
            time_unit_ns,
            cap_unit_pf,
            leakage,
            leakage_rails: rails.len(),
            fallback_leakage,
        };
        model.pins = logic
            .pins
            .iter()
            .map(|pin| PinModel::new(&model, pin, raw))
            .collect();
        model
    }

    fn leakage(&self, instance: &Instance<'_>, scratch: &mut Vec<f64>) -> f64 {
        scratch.clear();
        scratch.resize(self.leakage_rails, 0.0);
        let mut conditioned = 0.0;
        for arc in &self.leakage {
            let probability = instance.probability(Some(&arc.when));
            conditioned += probability * arc.value;
            scratch[arc.rail] += probability;
        }
        let coverage = scratch.iter().copied().fold(0.0, f64::max).min(1.0);
        (conditioned + (1.0 - coverage) * self.fallback_leakage)
            * self.lib.units.leakage_power.scale
            * NW
    }
}

fn positive_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn nominal_voltage(lib: &Library, extra: Option<&ExtraLibrary>) -> f64 {
    let op = lib
        .default_operating_conditions
        .as_deref()
        .and_then(|name| lib.operating_condition(name))
        .and_then(|cond| cond.voltage);
    let nominal = extra
        .and_then(|lib| lib.nom_voltage)
        .or(lib.nom_voltage)
        .or(op)
        .or_else(|| extra.and_then(|lib| lib.voltage_map.values().copied().reduce(f64::max)));
    nominal.unwrap_or(1.0) * lib.units.voltage.scale
}

fn supply_voltage(lib: &Library, cell: &Cell, pin: &Pin, extra: Option<&ExtraLibrary>) -> f64 {
    let lookup = |pin_name: &str| {
        let raw = extra?;
        let name = cell
            .pg_pin_groups
            .iter()
            .find(|pg| pg.name == pin_name)
            .and_then(|pg| pg.voltage_name.as_deref())
            .unwrap_or(pin_name);
        raw.voltage_map
            .get(name)
            .map(|value| value * lib.units.voltage.scale)
    };
    let power = pin
        .related_power_pin
        .as_deref()
        .and_then(lookup)
        .unwrap_or_else(|| nominal_voltage(lib, extra));
    let ground = pin
        .related_ground_pin
        .as_deref()
        .and_then(lookup)
        .unwrap_or(0.0);
    (power - ground).max(0.0)
}

struct Calculator<'a> {
    timing: &'a CornerAnalysis,
    caps: &'a [f64],
}

impl Calculator<'_> {
    fn load(&self, view: &NetlistView<'_>, node: NodeId) -> f64 {
        match view.node_net(node) {
            NetTarget::Net(net) => self.caps[net.index()],
            NetTarget::Const(_) => 0.0,
        }
    }

    fn instance(
        &self,
        instance: &Instance<'_>,
        model: &PowerModel<'_>,
        scratch: &mut Vec<f64>,
    ) -> Power {
        let mut internal = 0.0;
        let mut switching = 0.0;
        for (slot, &node) in instance.nodes.iter().enumerate() {
            let pin = instance.logic.pins[slot];
            let pin_model = &model.pins[slot];
            let activity = instance.signal(&pin.name).activity;
            if activity.density() == 0.0 {
                continue;
            }
            if matches!(pin.direction, Direction::Output | Direction::Inout) {
                let cap = node.map_or(0.0, |node| self.load(instance.view, node));
                switching += 0.5 * activity.density() * cap * PF * pin_model.supply_v.powi(2);
                internal +=
                    self.output_internal(instance, node, model, pin_model, activity, cap, scratch);
            } else {
                for arc in &pin_model.arcs {
                    let p = instance.probability(arc.weight.as_ref());
                    let cap = arc
                        .related_output
                        .and_then(|name| instance.pin(name))
                        .map_or(0.0, |output| self.load(instance.view, output));
                    internal += p * self.arc_rate(arc, node, activity, cap, model);
                }
            }
        }
        Power::new(
            internal * model.energy_j,
            switching,
            model.leakage(instance, scratch),
        )
    }

    fn output_internal(
        &self,
        instance: &Instance<'_>,
        node: Option<NodeId>,
        model: &PowerModel<'_>,
        pin: &PinModel<'_>,
        activity: Activity,
        cap: f64,
        scratch: &mut Vec<f64>,
    ) -> f64 {
        // Related events compete to explain each measured or propagated output transition.
        // Normalize the activity-weighted characterization separately for each supply rail.
        scratch.clear();
        scratch.resize(2 * pin.rail_count, 0.0);
        let mut independent = 0.0;
        for arc in &pin.arcs {
            let probability = instance.probability(arc.weight.as_ref());
            if probability == 0.0 {
                continue;
            }
            if let Some(related) = arc.related {
                let source = instance.pin(related);
                let weight = probability * instance.signal(related).activity.density();
                if weight > 0.0 {
                    scratch[2 * arc.rail] += weight;
                    scratch[2 * arc.rail + 1] +=
                        weight * self.arc_rate(arc, source, activity, cap, model);
                }
            } else {
                independent += probability * self.arc_rate(arc, node, activity, cap, model);
            }
        }
        independent
            + scratch
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|v| v[0] > 0.0)
                .map(|v| v[1] / v[0])
                .sum::<f64>()
    }

    fn arc_rate(
        &self,
        arc: &InternalArc<'_>,
        source: Option<NodeId>,
        activity: Activity,
        cap_pf: f64,
        model: &PowerModel<'_>,
    ) -> f64 {
        let slew = |tr| {
            source.map_or(0.0, |node| {
                // Timing also tracks the propagated slew of clock-as-data. Power tables on
                // an ideal clock network use the clock's constrained transition at each pin.
                let clocks = &self.timing.clock_model;
                let value = clocks
                    .node_clocks(node)
                    .iter()
                    .filter(|(clock, _)| !clocks.is_propagated(*clock))
                    .map(|&(clock, _)| clocks.clock_transition(clock, tr, An::Late))
                    .reduce(f64::max)
                    .unwrap_or_else(|| self.timing.slew(node, tr, An::Late));
                if value.is_finite() {
                    value.max(0.0)
                } else {
                    0.0
                }
            })
        };
        let cap = cap_pf / model.cap_unit_pf;
        let rates = [activity.rise_hz, activity.fall_hz];
        Tr::ALL
            .into_iter()
            .filter_map(|tr| {
                let table = arc.tables[tr.index()]?;
                let input_edge = if arc.sense == Some(TimingSense::NegativeUnate) {
                    tr.opposite()
                } else {
                    tr
                };
                let transition = slew(input_edge) / model.time_unit_ns;
                let energy = table.lookup_slew_load(transition, cap);
                Some(energy * rates[tr.index()])
            })
            .sum()
    }
}
