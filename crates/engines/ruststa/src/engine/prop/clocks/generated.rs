// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Generated clock waveforms and their link to the physical master clock network.

use std::collections::BTreeMap;

use rusteda_core::diag::Diag;

use crate::engine::input::constr::CompiledClock;
use crate::engine::types::{ClockId, NodeId, Tr};

/// Bound the dependency chain and the work of resolving or traversing generated source paths.
pub const MAX_GENERATED_DEPTH: usize = 32;

/// Source relationship and the master waveform edge responsible for each generated edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeneratedClock {
    pub master: ClockId,
    pub source: NodeId,
    pub master_edges: [Tr; 2],
    pub combinational: bool,
}

/// Generated clock definitions in the order needed to seed their source paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeneratedClocks {
    by_id: BTreeMap<ClockId, GeneratedClock>,
    order: Vec<ClockId>,
}

impl GeneratedClocks {
    pub fn get(&self, id: ClockId) -> Option<&GeneratedClock> {
        self.by_id.get(&id)
    }

    pub fn order(&self) -> &[ClockId] {
        &self.order
    }

    pub(crate) fn push(&mut self, clock: ClockId, generated: GeneratedClock) {
        self.order.push(clock);
        self.by_id.insert(clock, generated);
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WaveformSpec {
    pub divide_by: Option<u32>,
    pub multiply_by: Option<u32>,
    pub duty_cycle: Option<f64>,
    pub edges: Option<[u32; 3]>,
    pub edge_shift_ns: Option<[f64; 3]>,
    pub invert: bool,
    pub combinational: bool,
}

impl WaveformSpec {
    pub(crate) fn derive(self, master: &CompiledClock) -> Result<(f64, [f64; 2], [Tr; 2]), Diag> {
        let invalid = |msg: &str| Diag::error("D0120", msg);
        if self.divide_by.is_some() as u8
            + self.multiply_by.is_some() as u8
            + self.edges.is_some() as u8
            + self.combinational as u8
            != 1
            || self.divide_by == Some(0)
            || self.multiply_by == Some(0)
        {
            return Err(invalid(
                "create_generated_clock requires one positive divisor, multiplier, edge list or -combinational",
            ));
        }
        if self.duty_cycle.is_some_and(|d| !(0.0 < d && d < 100.0))
            || self.duty_cycle.is_some() && self.multiply_by.is_none()
        {
            return Err(invalid(
                "generated clock duty cycle requires -multiply_by and a percentage between 0 and 100",
            ));
        }
        if self.edge_shift_ns.is_some() && self.edges.is_none() {
            return Err(invalid("generated clock edge shifts require -edges"));
        }
        let [rise, fall] = master.waveform_ns;
        let mut master_edges = Tr::ALL;
        let (period, mut waveform) = if let Some([a, b, c]) = self.edges {
            if a == 0 || a >= b || b >= c {
                return Err(invalid(
                    "generated clock edge indices must be positive and strictly increasing",
                ));
            }
            let phases = [a, b, c].map(|i| (((i - 1) % 2) as usize, (i - 1) / 2));
            let shift = self.edge_shift_ns.unwrap_or_default();
            let [t0, t1, t2] = std::array::from_fn(|i| {
                let (phase, cycle) = phases[i];
                master.waveform_ns[phase] + f64::from(cycle) * master.period_ns + shift[i]
            });
            master_edges = [Tr::ALL[phases[0].0], Tr::ALL[phases[1].0]];
            (t2 - t0, [t0, t1])
        } else if let Some(multiplier) = self.multiply_by {
            let period = master.period_ns / f64::from(multiplier);
            let r = rise / f64::from(multiplier);
            let f = self
                .duty_cycle
                .map_or(fall / f64::from(multiplier), |d| r + period * d / 100.0);
            (period, [r, f])
        } else {
            let divisor = self.divide_by.unwrap_or(1);
            let period = master.period_ns * f64::from(divisor);
            if divisor > 1 && divisor.is_power_of_two() {
                master_edges = [Tr::Rise; 2];
                (period, [rise, rise + period / 2.0])
            } else {
                (
                    period,
                    [rise * f64::from(divisor), fall * f64::from(divisor)],
                )
            }
        };
        if !period.is_finite()
            || !waveform.iter().all(|t| t.is_finite())
            || waveform[1] <= waveform[0]
            || waveform[1] - waveform[0] >= period
        {
            return Err(invalid(
                "generated clock waveform must have a positive period and pulse width",
            ));
        }
        if self.invert {
            waveform = [waveform[1], waveform[0] + period];
            master_edges.swap(0, 1);
        }
        Ok((period, waveform, master_edges))
    }
}
