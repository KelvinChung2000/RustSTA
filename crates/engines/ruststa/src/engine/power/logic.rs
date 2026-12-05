// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Boolean probability and directional Boolean-difference activity.

use rusteda_core::liberty::{Func, var_mask};

use super::{Activity, NetRow, NodeId};

const EXACT_ROOTS: usize = 6;
const EXACT_LOCAL: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Atom {
    Net(NetRow),
    Pin(NodeId),
}

const EMPTY_ROOT: Atom = Atom::Net(NetRow(0));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cone {
    roots: [Atom; EXACT_ROOTS],
    count: u8,
    truth: u64,
}

impl Cone {
    fn roots(&self) -> &[Atom] {
        &self.roots[..usize::from(self.count)]
    }

    fn lifted(self, roots: &[Atom]) -> u64 {
        if self.roots() == roots {
            return self.truth;
        }
        if self.count == 0 {
            return if self.truth == 0 { 0 } else { u64::MAX };
        }
        let mut positions = [0; EXACT_ROOTS];
        for (i, root) in self.roots().iter().enumerate() {
            positions[i] = roots
                .iter()
                .position(|candidate| candidate == root)
                .expect("union of roots");
        }
        if self.count == 1 {
            let mask = var_mask(positions[0]);
            return if self.truth == 2 { mask } else { !mask };
        }
        let mut mask = 0;
        for assignment in 0..(1usize << roots.len()) {
            let mut local = 0;
            for (i, pos) in positions[..usize::from(self.count)].iter().enumerate() {
                local |= ((assignment >> pos) & 1) << i;
            }
            mask |= ((self.truth >> local) & 1) << assignment;
        }
        mask
    }

    fn from_truth(roots: &[Atom], mut truth: u64) -> Self {
        let mut compact = [EMPTY_ROOT; EXACT_ROOTS];
        compact[..roots.len()].copy_from_slice(roots);
        let mut len = roots.len();
        for bit in (0..roots.len()).rev() {
            if (truth ^ (truth >> (1 << bit))) & !var_mask(bit) & truth_mask(len) == 0 {
                let mut reduced = 0;
                for assignment in 0..(1 << (len - 1)) {
                    let low = assignment & ((1 << bit) - 1);
                    let high = (assignment ^ low) << 1;
                    reduced |= ((truth >> (low | high)) & 1) << assignment;
                }
                truth = reduced;
                compact.copy_within(bit + 1..len, bit);
                len -= 1;
            }
        }
        compact[len..].fill(EMPTY_ROOT);
        Self {
            roots: compact,
            count: len as u8,
            truth,
        }
    }

    fn complement(&self, other: &Self) -> bool {
        self.roots() == other.roots()
            && self.truth ^ other.truth == truth_mask(usize::from(self.count))
    }
}

fn truth_mask(len: usize) -> u64 {
    u64::MAX >> (64 - (1 << len))
}

/// A signal can carry its exact Boolean function of at most six independent roots across cells.
#[derive(Debug, Clone, Copy)]
pub(super) struct Signal {
    pub activity: Activity,
    cone: Option<Cone>,
}

impl Signal {
    pub fn opaque(activity: Activity) -> Self {
        Self {
            activity,
            cone: None,
        }
    }

    pub fn unknown() -> Self {
        Self::opaque(Activity::from_density(0.5, 0.0))
    }

    pub fn constant(value: bool) -> Self {
        Self {
            activity: Activity::constant(value),
            cone: Some(Cone {
                roots: [EMPTY_ROOT; EXACT_ROOTS],
                count: 0,
                truth: u64::from(value),
            }),
        }
    }

    pub fn root(atom: Atom, activity: Activity) -> Self {
        if activity.density() == 0.0 && matches!(activity.duty, 0.0 | 1.0) {
            return Self::constant(activity.duty == 1.0);
        }
        let mut roots = [EMPTY_ROOT; EXACT_ROOTS];
        roots[0] = atom;
        Self {
            activity,
            cone: Some(Cone {
                roots,
                count: 1,
                truth: 2,
            }),
        }
    }

    pub fn with_root(self, atom: Atom) -> Self {
        if self.cone.is_none() {
            Self::root(atom, self.activity)
        } else {
            self
        }
    }

    pub fn inverted(self) -> Self {
        Self {
            activity: self.activity.inverted(),
            cone: self.cone.map(|mut cone| {
                cone.truth ^= truth_mask(usize::from(cone.count));
                cone
            }),
        }
    }

    pub fn equivalent(self, other: Self) -> bool {
        self.cone == other.cone
            && (self.activity.duty - other.activity.duty).abs() <= 1e-12
            && close_rate(self.activity.rise_hz, other.activity.rise_hz)
            && close_rate(self.activity.fall_hz, other.activity.fall_hz)
    }
}

fn close_rate(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0)
}

#[derive(Debug)]
enum Op {
    Constant(bool),
    Variable(usize),
    Not(usize),
    And(usize, usize),
    Or(usize, usize),
    Xor(usize, usize),
}

/// The compiled expression evaluates 64 truth assignments with each bitwise operation.
#[derive(Debug)]
pub(super) struct Expr {
    pub vars: Vec<String>,
    ops: Vec<Op>,
}

impl Expr {
    pub fn new(func: &Func) -> Self {
        let mut expr = Self {
            vars: Vec::new(),
            ops: Vec::new(),
        };
        expr.compile(func);
        expr
    }

    fn compile(&mut self, func: &Func) -> usize {
        let op = match func {
            Func::Const(value) => Op::Constant(*value),
            Func::Var(name) => {
                let index = self.vars.iter().position(|n| n == name).unwrap_or_else(|| {
                    self.vars.push(name.clone());
                    self.vars.len() - 1
                });
                Op::Variable(index)
            }
            Func::Not(a) => Op::Not(self.compile(a)),
            Func::And(a, b) => Op::And(self.compile(a), self.compile(b)),
            Func::Or(a, b) => Op::Or(self.compile(a), self.compile(b)),
            Func::Xor(a, b) => Op::Xor(self.compile(a), self.compile(b)),
        };
        let index = self.ops.len();
        self.ops.push(op);
        index
    }

    fn mask(&self, input: impl Fn(usize) -> u64, states: &mut [u64]) -> u64 {
        for (index, op) in self.ops.iter().enumerate() {
            states[index] = match *op {
                Op::Constant(value) => {
                    if value {
                        u64::MAX
                    } else {
                        0
                    }
                }
                Op::Variable(index) => input(index),
                Op::Not(a) => !states[a],
                Op::And(a, b) => states[a] & states[b],
                Op::Or(a, b) => states[a] | states[b],
                Op::Xor(a, b) => states[a] ^ states[b],
            };
        }
        states[self.ops.len() - 1]
    }

    pub fn probability(
        &self,
        lookup: impl Fn(&str) -> Signal,
        root: impl Fn(Atom) -> Activity,
    ) -> f64 {
        self.evaluate(lookup, root, false).activity.duty
    }

    pub fn propagate(
        &self,
        lookup: impl Fn(&str) -> Signal,
        root: impl Fn(Atom) -> Activity,
    ) -> Signal {
        self.evaluate(lookup, root, true)
    }

    fn evaluate(
        &self,
        lookup: impl Fn(&str) -> Signal,
        root: impl Fn(Atom) -> Activity,
        toggles: bool,
    ) -> Signal {
        let mut small_inputs = [Signal::unknown(); EXACT_ROOTS];
        let large_inputs;
        let inputs = if self.vars.len() <= EXACT_ROOTS {
            for (input, name) in small_inputs.iter_mut().zip(&self.vars) {
                *input = lookup(name);
            }
            &small_inputs[..self.vars.len()]
        } else {
            large_inputs = self
                .vars
                .iter()
                .map(|name| lookup(name))
                .collect::<Vec<_>>();
            &large_inputs
        };
        let mut small_states = [0; 64];
        let mut large_states;
        let states = if self.ops.len() <= small_states.len() {
            &mut small_states[..self.ops.len()]
        } else {
            large_states = vec![0; self.ops.len()];
            large_states.as_mut_slice()
        };
        let mut roots = [EMPTY_ROOT; EXACT_ROOTS];
        if let Some(len) = union(inputs, &mut roots) {
            let roots = &roots[..len];
            let truth = self.mask(
                |i| inputs[i].cone.expect("bounded cone").lifted(roots),
                states,
            ) & truth_mask(len);
            let mut atoms = [Activity::constant(false); EXACT_ROOTS];
            for (index, &atom) in roots.iter().enumerate() {
                atoms[index] = root(atom);
            }
            let activity = measure(&atoms[..len], |i| (truth >> i) & 1 != 0, toggles);
            return Signal {
                activity,
                cone: toggles.then(|| Cone::from_truth(roots, truth)),
            };
        }

        // Wide cones cannot preserve arbitrary joint distributions. Keep identical and
        // complementary local inputs tied before estimating the remaining distinct inputs.
        let mut unique: Vec<Signal> = Vec::new();
        let variables: Vec<_> = inputs
            .iter()
            .map(|input| {
                if let Some(cone) = input.cone {
                    for (index, other) in unique.iter().enumerate() {
                        if let Some(other) = other.cone {
                            if cone == other {
                                return (index, false);
                            }
                            if cone.complement(&other) {
                                return (index, true);
                            }
                        }
                    }
                }
                let index = unique.len();
                unique.push(*input);
                (index, false)
            })
            .collect();
        let activity: Vec<_> = unique.iter().map(|signal| signal.activity).collect();
        let eval = |mask: &dyn Fn(usize) -> u64, states: &mut [u64]| {
            self.mask(
                |i| {
                    let (index, inverted) = variables[i];
                    let bits = mask(index);
                    if inverted { !bits } else { bits }
                },
                states,
            )
        };
        let estimate = if unique.len() <= EXACT_LOCAL {
            let truth: Vec<_> = (0..((1 << unique.len()) as usize).div_ceil(64))
                .map(|block| {
                    eval(
                        &|index| {
                            if index < EXACT_ROOTS {
                                var_mask(index)
                            } else if (block >> (index - EXACT_ROOTS)) & 1 != 0 {
                                u64::MAX
                            } else {
                                0
                            }
                        },
                        states,
                    )
                })
                .collect();
            measure(&activity, |i| (truth[i / 64] >> (i % 64)) & 1 != 0, toggles)
        } else if let Some(activity) = self.read_once(&activity, &variables) {
            activity
        } else {
            sample(&activity, eval, states, toggles)
        };
        Signal::opaque(estimate)
    }

    /// A read-once expression has independent operands at every binary operation. Compute its
    /// probabilities directly, including rare states that a fixed-size sample may never see.
    fn read_once(&self, inputs: &[Activity], variables: &[(usize, bool)]) -> Option<Activity> {
        let mut seen = vec![false; inputs.len()];
        for op in &self.ops {
            if let Op::Variable(index) = *op
                && std::mem::replace(&mut seen[variables[index].0], true)
            {
                return None;
            }
        }
        let mut results: Vec<Activity> = Vec::with_capacity(self.ops.len());
        for op in &self.ops {
            let value = match *op {
                Op::Constant(value) => Activity::constant(value),
                Op::Variable(variable) => {
                    let (index, inverted) = variables[variable];
                    if inverted {
                        inputs[index].inverted()
                    } else {
                        inputs[index]
                    }
                }
                Op::Not(a) => results[a].inverted(),
                Op::And(a, b) => independent_and(results[a], results[b]),
                Op::Or(a, b) => {
                    independent_and(results[a].inverted(), results[b].inverted()).inverted()
                }
                Op::Xor(a, b) => {
                    let (a, b) = (results[a], results[b]);
                    let pa = 1.0 - a.duty;
                    let pb = 1.0 - b.duty;
                    Activity {
                        duty: a.duty * pb + b.duty * pa,
                        rise_hz: a.rise_hz * pb
                            + a.fall_hz * b.duty
                            + b.rise_hz * pa
                            + b.fall_hz * a.duty,
                        fall_hz: a.fall_hz * pb
                            + a.rise_hz * b.duty
                            + b.fall_hz * pa
                            + b.rise_hz * a.duty,
                    }
                }
            };
            results.push(value);
        }
        results.pop()
    }
}

fn independent_and(a: Activity, b: Activity) -> Activity {
    Activity {
        duty: a.duty * b.duty,
        rise_hz: a.rise_hz * b.duty + b.rise_hz * a.duty,
        fall_hz: a.fall_hz * b.duty + b.fall_hz * a.duty,
    }
}

fn union(inputs: &[Signal], roots: &mut [Atom; EXACT_ROOTS]) -> Option<usize> {
    let mut len = 0;
    for input in inputs {
        for &root in input.cone.as_ref()?.roots() {
            if roots[..len].contains(&root) {
                continue;
            }
            *roots.get_mut(len)? = root;
            len += 1;
        }
    }
    roots[..len].sort_unstable();
    Some(len)
}

fn measure(inputs: &[Activity], value: impl Fn(usize) -> bool, toggles: bool) -> Activity {
    let mut result = Activity::constant(false);
    for assignment in 0..(1 << inputs.len()) {
        let odds = |skip: Option<usize>| {
            inputs
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != skip)
                .map(|(index, input)| {
                    if assignment & (1 << index) == 0 {
                        1.0 - input.duty
                    } else {
                        input.duty
                    }
                })
                .product::<f64>()
        };
        let high = value(assignment);
        if high {
            result.duty += odds(None);
        }
        if toggles {
            for (index, &input) in inputs.iter().enumerate() {
                let bit = 1 << index;
                if assignment & bit == 0 && input.density() > 0.0 && high != value(assignment | bit)
                {
                    let rate = if high { input.inverted() } else { input };
                    let probability = odds(Some(index));
                    result.rise_hz += rate.rise_hz * probability;
                    result.fall_hz += rate.fall_hz * probability;
                }
            }
        }
    }
    result.duty = result.duty.clamp(0.0, 1.0);
    result
}

fn sample(
    inputs: &[Activity],
    eval: impl Fn(&dyn Fn(usize) -> u64, &mut [u64]) -> u64,
    states: &mut [u64],
    toggles: bool,
) -> Activity {
    const BLOCKS: u64 = 8;
    const POINTS: f64 = (64 * BLOCKS) as f64;
    let mut result = Activity::constant(false);
    let mut masks = vec![0u64; inputs.len()];
    for block in 0..BLOCKS {
        for (i, (mask, input)) in masks.iter_mut().zip(inputs).enumerate() {
            *mask = (0..64).fold(0, |result, bit| {
                let point = block * 64 + bit;
                let seed = point ^ (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let random = mix(seed) >> 11;
                let high = (random as f64) < input.duty * (1u64 << 53) as f64;
                result | (u64::from(high) << bit)
            });
        }
        result.duty += f64::from(eval(&|index| masks[index], states).count_ones()) / POINTS;
        if toggles {
            for (i, input) in inputs.iter().enumerate() {
                if input.density() == 0.0 {
                    continue;
                }
                let low = eval(&|index| if index == i { 0 } else { masks[index] }, states);
                let high = eval(
                    &|index| if index == i { u64::MAX } else { masks[index] },
                    states,
                );
                let positive = f64::from((!low & high).count_ones()) / POINTS;
                let negative = f64::from((low & !high).count_ones()) / POINTS;
                result.rise_hz += positive * input.rise_hz + negative * input.fall_hz;
                result.fall_hz += positive * input.fall_hz + negative * input.rise_hz;
            }
        }
    }
    result
}

fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// The Boolean difference of a function with respect to a named pin.
pub(super) fn sensitivity(function: &Func, pin: &str) -> Func {
    Func::Xor(
        Box::new(cofactor(function, pin, false)),
        Box::new(cofactor(function, pin, true)),
    )
}

fn cofactor(function: &Func, pin: &str, value: bool) -> Func {
    match function {
        Func::Var(name) if name == pin => Func::Const(value),
        Func::Not(a) => Func::Not(Box::new(cofactor(a, pin, value))),
        Func::And(a, b) => Func::And(
            Box::new(cofactor(a, pin, value)),
            Box::new(cofactor(b, pin, value)),
        ),
        Func::Or(a, b) => Func::Or(
            Box::new(cofactor(a, pin, value)),
            Box::new(cofactor(b, pin, value)),
        ),
        Func::Xor(a, b) => Func::Xor(
            Box::new(cofactor(a, pin, value)),
            Box::new(cofactor(b, pin, value)),
        ),
        _ => function.clone(),
    }
}

#[cfg(test)]
mod tests {
    use rusteda_formats::liberty::parse_function;

    use super::*;

    fn eval(text: &str, a: Signal, b: Signal, root: impl Fn(Atom) -> Activity) -> Signal {
        Expr::new(&parse_function(text).unwrap())
            .propagate(|name| if name == "A" { a } else { b }, root)
    }

    fn eq(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= 1e-12,
            "{actual} expected {expected}"
        );
    }

    #[test]
    fn exact_nand_nor_xor_boolean_difference() {
        let a = Activity::from_density(0.25, 2.0);
        let b = Activity::from_density(0.5, 6.0);
        let root_a = Atom::Net(NetRow(0));
        let root_b = Atom::Net(NetRow(1));
        for (text, duty, density) in [
            ("!(A & B)", 0.875, 2.5),
            ("!(A | B)", 0.375, 5.5),
            ("A ^ B", 0.5, 8.0),
        ] {
            let got = eval(
                text,
                Signal::root(root_a, a),
                Signal::root(root_b, b),
                |root| if root == root_a { a } else { b },
            )
            .activity;
            eq(got.duty, duty);
            eq(got.density(), density);
        }
    }

    #[test]
    fn inverter_chain_and_reconvergence_preserve_correlation() {
        let a = Activity {
            duty: 0.2,
            rise_hz: 7.0,
            fall_hz: 2.0,
        };
        let root = |_| a;
        let x = Signal::root(Atom::Net(NetRow(0)), a);
        let inv = eval("!A", x, x, root);
        assert_eq!(inv.activity, a.inverted());
        let again = eval("!A", inv, x, root);
        assert_eq!(again.activity, a);
        assert_eq!(
            eval("A & B", inv, x, root).activity,
            Activity::constant(false)
        );
        assert_eq!(
            eval("A ^ B", again, x, root).activity,
            Activity::constant(false)
        );
        assert_eq!(
            eval("A | B", inv, x, root).activity,
            Activity::constant(true)
        );
    }

    #[test]
    fn wide_logic_keeps_equivalent_and_complementary_local_inputs_tied() {
        let expr = Expr::new(&parse_function("(A ^ B) & (C | D | E | F | G | H | I)").unwrap());
        let activity = Activity::from_density(0.5, 1.0);
        let a = Signal::root(Atom::Net(NetRow(0)), activity);
        let got = expr.propagate(
            |name| match name {
                "A" | "B" => a,
                _ => Signal::root(Atom::Net(NetRow(u32::from(name.as_bytes()[0]))), activity),
            },
            |_| activity,
        );
        assert_eq!(got.activity, Activity::constant(false));
    }

    #[test]
    fn wide_read_once_logic_keeps_rare_events() {
        let names: Vec<_> = (0..20).map(|i| format!("A{i}")).collect();
        let expr = Expr::new(&parse_function(&names.join(" & ")).unwrap());
        let activity = Activity::from_density(0.25, 1.0);
        let got = expr.propagate(
            |name| Signal::root(Atom::Net(NetRow(name[1..].parse().unwrap())), activity),
            |_| activity,
        );
        assert_eq!(got.activity.duty, 0.25_f64.powi(20));
        assert_eq!(got.activity.density(), 20.0 * 0.25_f64.powi(19));
    }
}
