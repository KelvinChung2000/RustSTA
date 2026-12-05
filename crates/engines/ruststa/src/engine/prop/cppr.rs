// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Common clock path pessimism removal for propagated clock paths.

use std::sync::{Arc, Mutex, PoisonError};

use rustc_hash::FxHashMap;

use super::clocks::propagated::{ClockPoint, PropagatedClocks};
use super::tags::Tag;
use crate::engine::types::{An, ClockId, NodeId, Tr};

/// Controls whether opposite transitions on the common physical pin receive credit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CpprMode {
    #[default]
    SameTransition,
    SamePin,
}

/// Clock reconvergence pessimism removal.
pub trait Cppr {
    /// Credit for rising edges of one clock.
    fn credit(&self, clock: ClockId, launch: NodeId, capture: NodeId) -> f64;

    /// Credit for a specific pair of clock paths and analysis bounds.
    fn credit_edge(&self, launch: ClockPoint, capture: ClockPoint, setup: bool) -> f64 {
        let _ = setup;
        if launch.clock == capture.clock {
            self.credit(launch.clock, launch.pin, capture.pin)
        } else {
            0.0
        }
    }

    /// Credit using the actual launch provenance preserved by a data propagation tag.
    fn credit_tag(&self, tag: Tag, capture: ClockPoint, setup: bool) -> f64 {
        tag.launch.map_or(0.0, |(pin, tr)| {
            self.credit_edge(
                ClockPoint {
                    clock: tag.clock,
                    pin,
                    edge: tag.edge,
                    tr,
                },
                capture,
                setup,
            )
        })
    }
}

/// Ideal clocks and analyses with CPPR disabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoCppr;

impl Cppr for NoCppr {
    fn credit(&self, _clock: ClockId, _launch: NodeId, _capture: NodeId) -> f64 {
        0.0
    }
}

/// Pessimism removal over the per-edge predecessor DAG of a propagated clock model.
#[derive(Debug)]
pub struct ExactCppr {
    clocks: Option<Arc<PropagatedClocks>>,
    mode: CpprMode,
    cache_limit: usize,
    cache: Mutex<FxHashMap<(ClockPoint, ClockPoint, bool), f64>>,
}

impl ExactCppr {
    pub fn new(clocks: Option<Arc<PropagatedClocks>>, mode: CpprMode, cache_limit: usize) -> Self {
        Self {
            clocks,
            mode,
            cache_limit,
            cache: Mutex::default(),
        }
    }

    fn compute(&self, launch: ClockPoint, capture: ClockPoint, setup: bool) -> f64 {
        let Some(clocks) = &self.clocks else {
            return 0.0;
        };
        let launch_an = if setup { An::Late } else { An::Early };
        let capture_an = launch_an.opposite();
        let (launch_root, launch_path) = clocks.path(launch, launch_an);
        let (capture_root, capture_path) = clocks.path(capture, capture_an);
        if launch_root != capture_root {
            return 0.0;
        }
        let launch_nodes: FxHashMap<_, _> =
            launch_path.iter().map(|step| (step.pin, *step)).collect();
        let Some((l, c)) = capture_path.iter().rev().find_map(|capture| {
            launch_nodes
                .get(&capture.pin)
                .map(|launch| (*launch, *capture))
        }) else {
            return 0.0;
        };
        // The selected paths can diverge and share a pin again. Arrival at that
        // reconvergence is the earliest/latest arrival of the shared transition.
        if l.tr == c.tr {
            return (l.latency - c.latency).abs();
        }
        if self.mode == CpprMode::SameTransition {
            return 0.0;
        }

        // If the shared pin switches in opposite directions, remove only the
        // pessimism present in both transitions. A bound that bypasses the common
        // pin provides no credit for that transition.
        let spread = |point, bound, common: super::clocks::propagated::ClockStep| {
            let arrival = common
                .point
                .and_then(|p| clocks.arrival(p.clock, p.edge, p.pin, p.tr, bound))
                .map(|a| a.latency)
                .or_else(|| {
                    clocks
                        .path(point, bound)
                        .1
                        .into_iter()
                        .rev()
                        .find(|step| step.pin == common.pin && step.tr == common.tr)
                        .map(|step| step.latency)
                });
            arrival.map_or(0.0, |time| (time - common.latency).abs())
        };
        spread(launch, capture_an, l).min(spread(capture, launch_an, c))
    }
}

impl Cppr for ExactCppr {
    fn credit(&self, clock: ClockId, launch: NodeId, capture: NodeId) -> f64 {
        let point = |pin| ClockPoint {
            clock,
            pin,
            edge: Tr::Rise,
            tr: Tr::Rise,
        };
        self.credit_edge(point(launch), point(capture), true)
    }

    fn credit_edge(&self, launch: ClockPoint, capture: ClockPoint, setup: bool) -> f64 {
        if self.clocks.as_ref().is_none_or(|c| !c.has_spread) {
            return 0.0;
        }
        let key = (launch, capture, setup);
        if let Some(&v) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return v;
        }
        let v = self.compute(launch, capture, setup);
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() < self.cache_limit {
            cache.insert(key, v);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ideal_clocks_offer_no_credit() {
        let c: &dyn Cppr = &NoCppr;
        assert_eq!(c.credit(ClockId(0), NodeId(4), NodeId(11)), 0.0);
    }
}
