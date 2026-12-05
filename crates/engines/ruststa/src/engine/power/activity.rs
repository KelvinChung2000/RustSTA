// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Net and pin activity, clock seeding and bounded sequential feedback propagation.

use std::collections::{BTreeMap, VecDeque};

use rustc_hash::FxHashMap;
use rusteda_core::liberty::{Cell, Direction, Func, Pin, SeqKind, Sequential};
use rusteda_formats::sdc::CaseValue;

use crate::engine::input::constr::CompiledConstraints;
use crate::engine::input::netview::{NetTarget, NetlistView, NodeKind};

use super::logic::{Atom, Expr, Signal};
use super::{Activity, NetRow, NodeId, PowerError, PowerOptions};

#[derive(Debug)]
struct SeqModel<'a> {
    seq: &'a Sequential,
    data: Expr,
    clock: Expr,
    clear: Option<Expr>,
    preset: Option<Expr>,
    feedback: bool,
}

impl<'a> SeqModel<'a> {
    fn new(seq: &'a Sequential) -> Self {
        let data = Expr::new(&seq.data);
        Self {
            seq,
            feedback: data
                .vars
                .iter()
                .any(|name| name == &seq.state || name == &seq.state_n),
            data,
            clock: Expr::new(&seq.clock),
            clear: seq.clear.as_ref().map(Expr::new),
            preset: seq.preset.as_ref().map(Expr::new),
        }
    }

    fn variables(&self) -> impl Iterator<Item = &String> {
        self.data
            .vars
            .iter()
            .chain(&self.clock.vars)
            .chain(self.clear.iter().flat_map(|expr| &expr.vars))
            .chain(self.preset.iter().flat_map(|expr| &expr.vars))
    }

    fn polarity(&self, name: &str) -> Option<bool> {
        if self.seq.state == name {
            Some(true)
        } else if self.seq.state_n == name {
            Some(false)
        } else {
            None
        }
    }

    fn activity(&self, instance: &Instance<'_>) -> Activity {
        let base = |name: &str| instance.connected_signal(name);
        let root = |atom| instance.state.root(atom);
        let clock = self.clock.propagate(base, root).activity;
        let (data, capture_factor) = if self.feedback {
            self.feedback_data(instance, clock.rise_hz)
        } else {
            (self.data.propagate(base, root).activity, 1.0)
        };

        // Flip-flops can only capture on the active clock edge. A latch can also follow
        // changes arriving while it is transparent.
        let sample_cap =
            (2.0 * data.duty.min(1.0 - data.duty) * capture_factor).min(1.0) * clock.rise_hz;
        let cap = match self.seq.kind {
            SeqKind::FlipFlop => sample_cap,
            SeqKind::Latch => sample_cap + clock.duty * data.density(),
        };
        let captured = data.density().min(cap);
        let clear = self
            .clear
            .as_ref()
            .map_or(Activity::constant(false), |expr| {
                expr.propagate(base, root).activity
            });
        let preset = self
            .preset
            .as_ref()
            .map_or(Activity::constant(false), |expr| {
                expr.propagate(base, root).activity
            });
        let active = (1.0 - clear.duty) * (1.0 - preset.duty);
        let duty = active * data.duty + (1.0 - clear.duty) * preset.duty;
        let density = active * captured
            + clear.density() * data.duty
            + (1.0 - clear.duty) * preset.density() * (1.0 - data.duty);
        Activity::from_density(duty, density)
    }

    fn feedback_data(&self, instance: &Instance<'_>, edge_rate: f64) -> (Activity, f64) {
        let root = |atom| instance.state.root(atom);
        let lookup = |name: &str, state: Signal| {
            self.polarity(name).map_or_else(
                || instance.connected_signal(name),
                |positive| {
                    if positive {
                        state
                    } else {
                        Signal::opaque(state.activity.inverted())
                    }
                },
            )
        };
        let from_low = self
            .data
            .probability(|name| lookup(name, Signal::constant(false)), root);
        let from_high = self
            .data
            .probability(|name| lookup(name, Signal::constant(true)), root);
        let leave_high = 1.0 - from_high;
        let duty = if from_low + leave_high > 0.0 {
            from_low / (from_low + leave_high)
        } else {
            0.5
        };
        let data = self.data.propagate(
            |name| lookup(name, Signal::opaque(Activity::from_density(duty, 0.0))),
            root,
        );
        // The probability of leaving either state measures how often the next-state
        // equation permits a capture. For D with a hold enable this is P(enable).
        let factor = from_low + leave_high;
        let forced_toggle = (factor - 1.0).max(0.0);
        (
            Activity::from_density(duty, data.activity.density().max(forced_toggle * edge_rate)),
            factor,
        )
    }
}

#[derive(Debug)]
enum OutputKind {
    Logic(Expr),
    State {
        expression: Expr,
        sequentials: Vec<usize>,
    },
    ClockGate {
        clock: usize,
        enable: Option<usize>,
        test: Option<usize>,
        inactive_high: bool,
    },
}

#[derive(Debug)]
struct Output {
    kind: OutputKind,
    dependencies: Vec<usize>,
}

/// Cell pin slots correspond to CELL_PIN indices. Bind expressions once per instantiated type.
#[derive(Debug)]
pub(super) struct CellLogic<'a> {
    pub pins: Vec<&'a Pin>,
    pub slots: FxHashMap<&'a str, usize>,
    outputs: Vec<Option<Output>>,
    sequentials: Vec<SeqModel<'a>>,
}

impl<'a> CellLogic<'a> {
    pub fn new(view: &NetlistView<'_>, cell_row: u32, cell: &'a Cell) -> Self {
        let by_name: FxHashMap<_, _> = cell
            .pins
            .iter()
            .map(|pin| (pin.name.as_str(), pin))
            .collect();
        let pins: Vec<_> = (0..view.frozen().cell_pins(cell_row).len())
            .map(|slot| by_name[view.cell_pin_name(cell_row, slot as u32)])
            .collect();
        let slots: FxHashMap<_, _> = pins
            .iter()
            .enumerate()
            .map(|(i, pin)| (pin.name.as_str(), i))
            .collect();
        let sequentials: Vec<_> = cell.sequentials.iter().map(SeqModel::new).collect();
        let clock = pins.iter().position(|pin| pin.clock_gate_clock_pin);
        let enable = pins.iter().position(|pin| pin.clock_gate_enable_pin);
        let test = pins.iter().position(|pin| pin.clock_gate_test_pin);
        let outputs = pins
            .iter()
            .map(|pin| {
                if !matches!(pin.direction, Direction::Output | Direction::Inout) {
                    return None;
                }
                if pin.clock_gate_out_pin
                    && let Some(clock) = clock
                {
                    return Some(Output {
                        kind: OutputKind::ClockGate {
                            clock,
                            enable,
                            test,
                            inactive_high: cell
                                .clock_gating_integrated_cell
                                .as_deref()
                                .is_some_and(|kind| kind.contains("negedge")),
                        },
                        dependencies: [Some(clock), enable, test].into_iter().flatten().collect(),
                    });
                }
                let expression = Expr::new(pin.function.as_ref().or(pin.state_function.as_ref())?);
                let states: Vec<_> = sequentials
                    .iter()
                    .enumerate()
                    .filter(|(_, seq)| {
                        expression
                            .vars
                            .iter()
                            .any(|name| seq.polarity(name).is_some())
                    })
                    .map(|(index, _)| index)
                    .collect();
                let mut dependencies: Vec<_> = expression
                    .vars
                    .iter()
                    .chain(
                        states
                            .iter()
                            .flat_map(|&index| sequentials[index].variables()),
                    )
                    .filter_map(|name| slots.get(name.as_str()).copied())
                    .collect();
                dependencies.sort_unstable();
                dependencies.dedup();
                let kind = if states.is_empty() {
                    OutputKind::Logic(expression)
                } else {
                    OutputKind::State {
                        expression,
                        sequentials: states,
                    }
                };
                Some(Output { kind, dependencies })
            })
            .collect();
        Self {
            pins,
            slots,
            outputs,
            sequentials,
        }
    }
}

#[derive(Debug)]
pub(super) struct State {
    nets: Vec<Signal>,
    fixed: Vec<bool>,
    pins: FxHashMap<NodeId, Activity>,
    pub unsettled_feedback: usize,
}

impl State {
    fn set(&mut self, net: NetRow, activity: Activity) {
        self.nets[net.index()] = Signal::root(Atom::Net(net), activity);
        self.fixed[net.index()] = true;
    }

    fn root(&self, atom: Atom) -> Activity {
        match atom {
            Atom::Net(net) => self.nets[net.index()].activity,
            Atom::Pin(pin) => self.pins[&pin],
        }
    }

    pub fn node(&self, view: &NetlistView<'_>, node: NodeId) -> Signal {
        match view.node_net(node) {
            NetTarget::Const(value) => Signal::constant(value),
            NetTarget::Net(net) => self
                .pins
                .get(&node)
                .map_or(self.nets[net.index()], |&activity| {
                    Signal::root(Atom::Pin(node), activity)
                }),
        }
    }
}

pub(super) struct Instance<'a> {
    pub view: &'a NetlistView<'a>,
    pub logic: &'a CellLogic<'a>,
    pub nodes: &'a [Option<NodeId>],
    pub state: &'a State,
}

pub(super) fn bind_nodes(
    view: &NetlistView<'_>,
    inst: u32,
    pin_count: usize,
    nodes: &mut Vec<Option<NodeId>>,
) {
    nodes.clear();
    nodes.resize(pin_count, None);
    let netlist = view.frozen();
    for row in netlist.instance_pins(inst) {
        nodes[netlist.pin_cellpin[row] as usize] = Some(view.pin_row_node(row as u32));
    }
}

impl Instance<'_> {
    pub fn pin(&self, name: &str) -> Option<NodeId> {
        self.logic
            .slots
            .get(name)
            .and_then(|&slot| self.nodes[slot])
    }

    fn connected_signal(&self, name: &str) -> Signal {
        self.pin(name)
            .map_or_else(Signal::unknown, |pin| self.state.node(self.view, pin))
    }

    pub fn signal(&self, name: &str) -> Signal {
        if let Some(&slot) = self.logic.slots.get(name) {
            if let Some(node) = self.nodes[slot] {
                return self.state.node(self.view, node);
            }
            if self.logic.outputs[slot].is_some() {
                return self.output(slot);
            }
        }
        for seq in &self.logic.sequentials {
            if let Some(positive) = seq.polarity(name) {
                // Prefer observed Q/QN to an inferred state when evaluating power conditions.
                for (slot, pin) in self.logic.pins.iter().enumerate() {
                    if let Some(node) = self.nodes[slot]
                        && let Some(Func::Var(output)) = &pin.function
                        && let Some(out_positive) = seq.polarity(output)
                    {
                        let signal = self.state.node(self.view, node);
                        return if out_positive == positive {
                            signal
                        } else {
                            signal.inverted()
                        };
                    }
                }
                let activity = seq.activity(self);
                return Signal::opaque(if positive {
                    activity
                } else {
                    activity.inverted()
                });
            }
        }
        Signal::unknown()
    }

    pub fn probability(&self, expr: Option<&Expr>) -> f64 {
        expr.map_or(1.0, |expr| {
            expr.probability(|name| self.signal(name), |atom| self.state.root(atom))
        })
    }

    fn output(&self, slot: usize) -> Signal {
        let output = self.logic.outputs[slot]
            .as_ref()
            .expect("propagated output");
        let root = |atom| self.state.root(atom);
        match &output.kind {
            OutputKind::Logic(expr) => expr.propagate(|name| self.connected_signal(name), root),
            OutputKind::State {
                expression,
                sequentials,
            } => {
                let seqs: Vec<_> = sequentials
                    .iter()
                    .map(|&index| {
                        let seq = &self.logic.sequentials[index];
                        (seq, seq.activity(self))
                    })
                    .collect();
                let result = expression.propagate(
                    |name| {
                        for (seq, activity) in &seqs {
                            if let Some(positive) = seq.polarity(name) {
                                return Signal::opaque(if positive {
                                    *activity
                                } else {
                                    activity.inverted()
                                });
                            }
                        }
                        self.connected_signal(name)
                    },
                    root,
                );
                Signal::opaque(result.activity)
            }
            OutputKind::ClockGate {
                clock,
                enable,
                test,
                inactive_high,
            } => {
                let at = |slot: usize| {
                    self.nodes[slot]
                        .map_or_else(Signal::unknown, |node| self.state.node(self.view, node))
                };
                let clock = at(*clock);
                let enable = enable.map_or(1.0, |slot| at(slot).activity.duty);
                let test = test.map_or(0.0, |slot| at(slot).activity.duty);
                let enabled = enable + test * (1.0 - enable);
                if enabled == 1.0 {
                    return clock;
                }
                Signal::opaque(Activity {
                    duty: clock.activity.duty * enabled
                        + f64::from(*inactive_high) * (1.0 - enabled),
                    rise_hz: clock.activity.rise_hz * enabled,
                    fall_hz: clock.activity.fall_hz * enabled,
                })
            }
        }
    }
}

#[derive(Debug)]
struct Rule {
    net: NetRow,
    inst: u32,
    cell: usize,
    slot: usize,
}

pub(super) fn propagate(
    view: &NetlistView<'_>,
    cells: &[CellLogic<'_>],
    constraints: &CompiledConstraints,
    measured: &BTreeMap<NetRow, Activity>,
    fallback_period_ns: f64,
    options: &PowerOptions,
) -> Result<State, PowerError> {
    let mut state = seed(view, constraints, measured, fallback_period_ns, options)?;
    let mut rules = Vec::new();
    let mut drivers = vec![None; view.num_nets()];
    for &net in view.canonical_nets() {
        if !state.fixed[net.index()]
            && let [driver] = view.drivers(net)
            && let NodeKind::InstancePin {
                inst,
                cell,
                cell_pin,
                ..
            } = view.node_kind(*driver)
            && cells[cell as usize].outputs[cell_pin as usize].is_some()
        {
            drivers[net.index()] = Some(rules.len());
            rules.push(Rule {
                net,
                inst,
                cell: cell as usize,
                slot: cell_pin as usize,
            });
        }
    }
    let mut remaining = vec![0usize; rules.len()];
    let mut successors = vec![Vec::new(); rules.len()];
    let mut nodes = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let model = &cells[rule.cell];
        bind_nodes(view, rule.inst, model.pins.len(), &mut nodes);
        let output = model.outputs[rule.slot]
            .as_ref()
            .expect("propagated output");
        for &dependency in &output.dependencies {
            if let Some(node) = nodes[dependency]
                && !state.pins.contains_key(&node)
                && let NetTarget::Net(net) = view.node_net(node)
                && let Some(driver) = drivers[net.index()]
            {
                remaining[index] += 1;
                successors[driver].push(index);
            }
        }
    }
    let mut ready: VecDeque<_> = remaining
        .iter()
        .enumerate()
        .filter_map(|(i, &count)| (count == 0).then_some(i))
        .collect();
    let apply = |rule: &Rule, state: &mut State, nodes: &mut Vec<Option<NodeId>>| {
        let logic = &cells[rule.cell];
        bind_nodes(view, rule.inst, logic.pins.len(), nodes);
        let instance = Instance {
            view,
            logic,
            nodes,
            state,
        };
        let next = instance.output(rule.slot).with_root(Atom::Net(rule.net));
        let current = &mut state.nets[rule.net.index()];
        let changed = !current.equivalent(next);
        *current = next;
        changed
    };
    while let Some(index) = ready.pop_front() {
        apply(&rules[index], &mut state, &mut nodes);
        for &next in &successors[index] {
            remaining[next] -= 1;
            if remaining[next] == 0 {
                ready.push_back(next);
            }
        }
    }

    // Only feedback and its dependent cones remain. Use a deterministic work queue to
    // revisit affected rules, with a fixed maximum number of rounds for cyclic designs.
    ready.extend(
        remaining
            .iter()
            .enumerate()
            .filter_map(|(i, &count)| (count > 0).then_some(i)),
    );
    let mut queued: Vec<_> = remaining.iter().map(|&count| count > 0).collect();
    for _ in 0..options.limits.max_feedback_passes {
        if ready.is_empty() {
            break;
        }
        for _ in 0..ready.len() {
            let index = ready.pop_front().expect("queued rule");
            queued[index] = false;
            if apply(&rules[index], &mut state, &mut nodes) {
                for &next in &successors[index] {
                    if !queued[next] {
                        queued[next] = true;
                        ready.push_back(next);
                    }
                }
            }
        }
    }
    state.unsettled_feedback = ready.len();
    Ok(state)
}

fn seed(
    view: &NetlistView<'_>,
    constraints: &CompiledConstraints,
    measured: &BTreeMap<NetRow, Activity>,
    fallback_period_ns: f64,
    options: &PowerOptions,
) -> Result<State, PowerError> {
    let unknown = Activity::from_density(0.5, 0.0);
    let mut state = State {
        nets: (0..view.num_nets())
            .map(|index| Signal::root(Atom::Net(NetRow(index as u32)), unknown))
            .collect(),
        fixed: vec![false; view.num_nets()],
        pins: FxHashMap::default(),
        unsettled_feedback: 0,
    };
    let period_ns = constraints
        .clocks
        .iter()
        .map(|clock| clock.period_ns)
        .reduce(f64::min)
        .unwrap_or(fallback_period_ns);
    let frequency = 1e9 / period_ns;
    let input = Activity::from_density(options.input_duty, options.input_activity * frequency);
    input.validate()?;
    for index in 0..view.num_port_bits() {
        let node = NodeId(index as u32);
        if view.is_driver(node)
            && let NetTarget::Net(net) = view.node_net(node)
        {
            state.set(net, input);
        }
    }
    let mut clock_roots: BTreeMap<NetRow, f64> = BTreeMap::new();
    for clock in &constraints.clocks {
        for &source in &clock.sources {
            if let NetTarget::Net(net) = view.node_net(source) {
                let rate = 2e9 / clock.period_ns;
                clock_roots
                    .entry(net)
                    .and_modify(|previous| *previous = previous.max(rate))
                    .or_insert(rate);
            }
        }
    }
    for (net, rate) in clock_roots {
        let clock = Activity::from_density(0.5, rate);
        clock.validate()?;
        state.set(net, clock);
    }
    for (&net, &activity) in measured {
        state.set(net, activity);
    }
    let mut canonical = BTreeMap::new();
    for (&raw, &activity) in &options.net_overrides {
        if raw.index() >= view.num_nets() {
            return Err(PowerError::input(format!(
                "unknown activity override net row {}",
                raw.0
            )));
        }
        let NetTarget::Net(net) = view.resolve_net(raw) else {
            return Err(PowerError::input(
                "cannot assign activity to a constant net",
            ));
        };
        if canonical
            .insert(net, activity)
            .is_some_and(|prev| prev != activity)
        {
            return Err(PowerError::input(
                "conflicting activity overrides for net aliases",
            ));
        }
        state.set(net, activity);
    }
    for (&pin, &activity) in &options.pin_overrides {
        if pin.index() >= view.num_nodes() {
            return Err(PowerError::input(format!(
                "unknown activity override pin row {}",
                pin.0
            )));
        }
        set_pin(view, &mut state, pin, activity);
    }
    for (&pin, value) in &constraints.case_analysis {
        match value {
            CaseValue::Zero => set_pin(view, &mut state, pin, Activity::constant(false)),
            CaseValue::One => set_pin(view, &mut state, pin, Activity::constant(true)),
            _ => {}
        }
    }
    Ok(state)
}

fn set_pin(view: &NetlistView<'_>, state: &mut State, pin: NodeId, activity: Activity) {
    if let NetTarget::Net(net) = view.node_net(pin) {
        state.pins.insert(pin, activity);
        if view.is_driver(pin) {
            state.set(net, activity);
        }
    }
}

#[cfg(test)]
mod tests {
    use rusteda_core::netlist::PinDir;
    use rusteda_formats::{liberty, sdc, verilog::netlist::read_structural};

    use crate::engine::input::constr::CornerLibs;

    use super::*;

    #[test]
    fn dff_captures_at_the_gated_clock_rate_and_complements_qn() {
        let lib = liberty::read_text(
            r#"library (test) {
                time_unit : "1ns"; capacitive_load_unit (1, pf);
                cell (CG) {
                    clock_gating_integrated_cell : latch_posedge;
                    pin(CK) { direction : input; clock_gate_clock_pin : true; }
                    pin(E) { direction : input; clock_gate_enable_pin : true; }
                    pin(G) { direction : output; clock_gate_out_pin : true; }
                }
                cell (FF) {
                    ff (IQ, IQN) { clocked_on : "CK"; next_state : "D"; }
                    pin (CK) { direction : input; clock : true; }
                    pin (D) { direction : input; }
                    pin (Q) { direction : output; function : "IQ"; }
                    pin (QN) { direction : output; function : "IQN"; }
                }
            }"#,
            "test.lib",
        )
        .unwrap();
        let verilog = "module top(input clk, en, d, output q, qn);
            wire gclk; CG g(.CK(clk), .E(en), .G(gclk)); FF u(.CK(gclk), .D(d), .Q(q), .QN(qn));
            endmodule";
        let frozen = read_structural(verilog, "test.v", &|name| {
            Some(
                lib.cell(name)?
                    .pins
                    .iter()
                    .map(|pin| {
                        (
                            pin.name.clone(),
                            if pin.direction == Direction::Output {
                                PinDir::Output
                            } else {
                                PinDir::Input
                            },
                        )
                    })
                    .collect(),
            )
        })
        .unwrap()
        .freeze();
        let libs = std::slice::from_ref(&lib);
        let view = NetlistView::new(&frozen, libs).unwrap();
        let (sdc, _) = sdc::read_str("create_clock -period 10 [get_ports clk]");
        let constraints =
            CompiledConstraints::compile(&sdc, &frozen, &[CornerLibs::new("tt", libs)]).unwrap();
        let cells: Vec<_> = (0..view.num_cells() as u32)
            .map(|row| CellLogic::new(&view, row, lib.cell(view.cell_name(row)).unwrap()))
            .collect();
        let net = |name| {
            (0..view.num_nets() as u32)
                .map(NetRow)
                .find(|&r| view.net_name_str(r) == name)
                .unwrap()
        };
        let pin = |name| {
            (0..view.num_nodes() as u32)
                .map(NodeId)
                .find(|&r| view.node_name_str(r) == name)
                .unwrap()
        };
        for (enable, frequency) in [(0.0, 0.0), (0.25, 2.5e7), (1.0, 1.0e8)] {
            let options = PowerOptions {
                net_overrides: BTreeMap::from([(net("d"), Activity::from_density(0.25, 1e9))]),
                pin_overrides: BTreeMap::from([(pin("g/E"), Activity::from_density(enable, 0.0))]),
                ..PowerOptions::default()
            };
            let state =
                propagate(&view, &cells, &constraints, &BTreeMap::new(), 1.0, &options).unwrap();
            assert_eq!(
                state.nets[net("gclk").index()].activity.density(),
                2.0 * frequency
            );
            let q = state.nets[net("q").index()].activity;
            let qn = state.nets[net("qn").index()].activity;
            assert_eq!(q.duty, 0.25);
            assert_eq!(q.density(), 0.5 * frequency);
            assert_eq!(qn, q.inverted());
        }
    }
}
