// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

use rusteda_compute::rc::{Pi, Thresholds};
use rusteda_core::diag::Diag;

use super::{CurrentTable, CurrentVector, bracket, error, lerp};
use crate::engine::{analysis::ResourceLimits, types::DelaySlew};

/// Total far-node capacitance before and after the receiver threshold crossing, in pF.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Receiver {
    pub pre_pf: f64,
    pub post_pf: f64,
}

/// Delay and slew at the driver and at the remote node of the solved RC pi.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CcsPiTiming {
    pub root: DelaySlew,
    pub far: DelaySlew,
    pub effective_cap_pf: f64,
}

impl Receiver {
    fn charge(self, voltage: f64, split: f64) -> f64 {
        self.pre_pf * voltage.min(split) + self.post_pf * (voltage - split).max(0.0)
    }
}

/// Integrates the current source, wire and piecewise-linear receiver charge. Capacitance
/// selects the current waveform from the characterized load axis and is charge-matched at
/// the driver threshold. The driver delay is relative to each vector's input reference time.
pub fn solve_ccs_pi(
    current: &CurrentTable,
    input_slew_ns: f64,
    pi: Pi,
    receiver: Receiver,
    voltage: f64,
    thresholds: Thresholds,
    limits: &ResourceLimits,
) -> Result<CcsPiTiming, Diag> {
    solve_with_receiver(
        current,
        input_slew_ns,
        pi,
        voltage,
        thresholds,
        limits,
        |_, _| receiver,
    )
}

pub(super) fn solve_with_receiver(
    current: &CurrentTable,
    slew: f64,
    pi: Pi,
    voltage: f64,
    thresholds: Thresholds,
    limits: &ResourceLimits,
    mut receiver: impl FnMut(f64, f64) -> Receiver,
) -> Result<CcsPiTiming, Diag> {
    thresholds.validate().map_err(|e| error(e.to_string()))?;
    pi.validate().map_err(|e| error(e.to_string()))?;
    if pi.resistance <= 0.0
        || voltage <= 0.0
        || !voltage.is_finite()
        || !slew.is_finite()
        || slew < 0.0
        || limits.max_ccs_iterations == 0
    {
        return Err(error("invalid CCS driver parameters"));
    }
    let mut caps = receiver(slew, pi.total());
    let mut load = pi.near + caps.pre_pf;
    for _ in 0..limits.max_ccs_iterations {
        let waveform = Blend::new(current, slew, load);
        let timing = integrate(
            waveform,
            pi,
            caps,
            voltage,
            thresholds,
            limits.max_ccs_steps,
        )?;
        let update = receiver(timing.far.slew, timing.effective_cap_pf);
        let next = timing.effective_cap_pf;
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-4 * a.abs().max(b.abs()).max(1e-9);
        if close(next, load)
            && close(update.pre_pf, caps.pre_pf)
            && close(update.post_pf, caps.post_pf)
        {
            return Ok(timing);
        }
        // Damping keeps a receiver table slope or a change of waveform bracket
        // from making the charge matching oscillate.
        load = lerp(load, next, 0.75);
        caps.pre_pf = lerp(caps.pre_pf, update.pre_pf, 0.75);
        caps.post_pf = lerp(caps.post_pf, update.post_pf, 0.75);
    }
    Err(error(
        "CCS effective and receiver capacitances did not converge within the iteration limit",
    ))
}

struct Blend<'a> {
    vectors: [(&'a CurrentVector, f64); 4],
}

impl<'a> Blend<'a> {
    fn new(table: &'a CurrentTable, slew: f64, load: f64) -> Self {
        let (a, b, sf) = bracket(&table.rows, slew, |row| row.slew_ns);
        let row = |r: usize, weight| {
            let vectors = &table.rows[r].vectors;
            let (c, d, cf) = bracket(vectors, load, |v| v.load_pf);
            [
                (&vectors[c], (1.0 - cf) * weight),
                (&vectors[d], cf * weight),
            ]
        };
        let [ac, ad] = row(a, 1.0 - sf);
        let [bc, bd] = row(b, sf);
        Self {
            vectors: [ac, ad, bc, bd],
        }
    }

    fn breakpoints(&self, budget: usize) -> Result<Vec<f64>, Diag> {
        let samples = self
            .vectors
            .iter()
            .filter(|(_, w)| *w > 0.0)
            .map(|(v, _)| v.times_ns.len())
            .sum::<usize>();
        if samples > budget.saturating_mul(4) {
            return Err(error("CCS waveform exceeds transient sample budget"));
        }
        let mut points = Vec::with_capacity(samples);
        for (vector, weight) in self.vectors {
            if weight > 0.0 {
                points.extend_from_slice(&vector.times_ns);
            }
        }
        points.sort_by(f64::total_cmp);
        points.dedup();
        Ok(points)
    }

    fn sample(&self, t: f64) -> f64 {
        self.vectors
            .iter()
            .filter(|(_, w)| *w > 0.0)
            .map(|(vector, weight)| {
                let times = &vector.times_ns;
                if t < times[0] || t > times[times.len() - 1] {
                    return 0.0;
                }
                let (a, b, f) = bracket(times, t, |&t| t);
                weight * lerp(vector.current_ma[a], vector.current_ma[b], f)
            })
            .sum()
    }
}

fn integrate(
    waveform: Blend<'_>,
    pi: Pi,
    caps: Receiver,
    supply: f64,
    trip: Thresholds,
    budget: usize,
) -> Result<CcsPiTiming, Diag> {
    if ![caps.pre_pf, caps.post_pf]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0)
        || caps.pre_pf + caps.post_pf <= 0.0
    {
        return Err(error("invalid CCS receiver capacitance"));
    }
    let points = waveform.breakpoints(budget)?;
    let start = points[0];
    let last = *points.last().expect("at least two CCS timepoints");
    let tau = pi.resistance * (pi.near + caps.pre_pf.max(caps.post_pf));
    let horizon = last + 16.0 * tau + (last - start);
    if !horizon.is_finite() || horizon <= start {
        return Err(error("invalid CCS transient time scale"));
    }
    let fine = (last - start) / 512.0;
    let coarse = fine.max(tau / 256.0);
    let root_trip = [
        trip.lower * supply,
        trip.output * supply,
        trip.upper * supply,
    ];
    let far_trip = [
        trip.lower * supply,
        trip.input * supply,
        trip.upper * supply,
    ];
    let receiver_trip = far_trip[1];
    let mut root_times = [None; 3];
    let mut far_times = [None; 3];
    let mut matched = None;
    let mut v = [0.0; 2];
    let mut t = start;
    let mut point = 1;
    let mut rail = false;
    for _ in 0..budget {
        let next = if let Some(&next_sample) = points.get(point) {
            let at = (t + fine).min(next_sample);
            if at == next_sample {
                point += 1;
            }
            at
        } else {
            (t + coarse).min(horizon)
        };
        let dt = next - t;
        if dt <= 0.0 {
            break;
        }
        // The breakpoints partition the waveform into linear segments, so the
        // midpoint value is the exact step-average injected current.
        let current = waveform.sample(t + dt / 2.0);
        let new = advance(pi, caps, supply, receiver_trip, v, current, dt, &mut rail);
        if !new.iter().all(|v| v.is_finite()) {
            return Err(error("nonfinite CCS waveform"));
        }
        for i in 0..3 {
            if root_times[i].is_none()
                && v[0] <= root_trip[i]
                && new[0] >= root_trip[i]
                && new[0] > v[0]
            {
                let fraction = (root_trip[i] - v[0]) / (new[0] - v[0]);
                root_times[i] = Some(lerp(t, next, fraction));
                if i == 1 {
                    let far = lerp(v[1], new[1], fraction);
                    matched =
                        Some(pi.near + caps.charge(far.max(0.0), receiver_trip) / root_trip[i]);
                }
            }
            if far_times[i].is_none()
                && v[1] <= far_trip[i]
                && new[1] >= far_trip[i]
                && new[1] > v[1]
            {
                far_times[i] = Some(lerp(t, next, (far_trip[i] - v[1]) / (new[1] - v[1])));
            }
        }
        if let ([Some(rl), Some(rm), Some(rh)], [Some(fl), Some(fm), Some(fh)], Some(load)) =
            (root_times, far_times, matched)
        {
            return Ok(CcsPiTiming {
                root: DelaySlew {
                    delay: rm,
                    slew: (rh - rl) / trip.derate,
                },
                far: DelaySlew {
                    delay: fm,
                    slew: (fh - fl) / trip.derate,
                },
                effective_cap_pf: load,
            });
        }
        v = new;
        t = next;
    }
    Err(error(
        "CCS transient did not cross the timing thresholds within the step budget",
    ))
}

/// One charge-conserving step. A receiver switch changes the slope of Q(V) but
/// leaves its intercept continuous at the switching voltage.
fn advance(
    pi: Pi,
    caps: Receiver,
    supply: f64,
    split: f64,
    old: [f64; 2],
    current: f64,
    dt: f64,
    rail: &mut bool,
) -> [f64; 2] {
    let prev_q = caps.charge(old[1], split);
    let gdt = dt / pi.resistance;
    // Backward Euler damps stiff steps. The ordinary step is trapezoidal.
    let theta = if gdt > 2.0 * pi.near.min(caps.pre_pf.min(caps.post_pf)) {
        1.0
    } else {
        0.5
    };
    let g = gdt * theta;
    let old_wire = (1.0 - theta) * gdt * (old[0] - old[1]);
    let root_rhs = pi.near * old[0] + current * dt - old_wire;
    let solve = |post: bool, clamped: bool| {
        let cap = if post { caps.post_pf } else { caps.pre_pf };
        let offset = if post {
            (caps.pre_pf - caps.post_pf) * split
        } else {
            0.0
        };
        let far_rhs = prev_q + old_wire - offset;
        if clamped {
            return [supply, (far_rhs + g * supply) / (cap + g)];
        }
        let denominator = pi.near * cap + g * (pi.near + cap);
        [
            (root_rhs * (cap + g) + g * far_rhs) / denominator,
            (far_rhs * (pi.near + g) + g * root_rhs) / denominator,
        ]
    };
    let state = |clamped| {
        let pre = solve(false, clamped);
        if pre[1] > split {
            solve(true, clamped)
        } else {
            pre
        }
    };
    let next = state(*rail);
    if next[0] > supply {
        // Once the output reaches its rail, the conducting output stage holds it
        // there while the remote load continues to charge.
        *rail = true;
        state(true)
    } else {
        next
    }
}
