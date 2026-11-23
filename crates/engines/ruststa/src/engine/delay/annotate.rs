// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Annotated arc delays: the in-memory form of SDF `IOPATH` and `INTERCONNECT` back-annotation
//! (`STA-REQ-0900` to `STA-REQ-0906`).

use std::collections::BTreeMap;

use rusteda_core::job::Diag;

use crate::engine::graph::TimingGraph;
use crate::engine::types::{An, NodeId, Tr};

/// The annotated delays of one arc in ns, before derating, by `[input tr][output tr][bound]`
/// (`STA-REQ-0900`). Every value is finite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArcDelays {
    delay: [[[f64; 2]; 2]; 2],
}

impl ArcDelays {
    /// Delays by `[input tr][output tr][bound]`; `T0090` when a value is not finite.
    pub fn new(delay: [[[f64; 2]; 2]; 2]) -> Result<Self, Diag> {
        if delay.iter().flatten().flatten().all(|d| d.is_finite()) {
            Ok(Self { delay })
        } else {
            Err(Diag::error(
                "T0090",
                format!("annotated arc delay {delay:?} is not finite (STA-REQ-0900)"),
            ))
        }
    }

    /// The same `early` and `late` delay for every input and output transition.
    pub fn uniform(early: f64, late: f64) -> Result<Self, Diag> {
        Self::new([[[early, late]; 2]; 2])
    }

    /// The delay for input transition `from`, output transition `to` and bound `an`.
    #[must_use]
    pub fn delay(&self, from: Tr, to: Tr, an: An) -> f64 {
        self.delay[from.index()][to.index()][an.index()]
    }
}

/// The annotated delays of one corner, keyed by the end nodes `(from, to)` of the arcs they
/// annotate (`STA-REQ-0900`, `STA-REQ-0905`). `K` is [`NodeId`] for an analysis and
/// [`SessionNodeKey`](crate::engine::incr::SessionNodeKey) for a timing session.
#[derive(Debug, Clone, PartialEq)]
pub struct DelayAnnotations<K: Ord> {
    arcs: BTreeMap<(K, K), ArcDelays>,
}

impl<K: Ord> Default for DelayAnnotations<K> {
    fn default() -> Self {
        Self {
            arcs: BTreeMap::new(),
        }
    }
}

impl<K: Ord + Copy> DelayAnnotations<K> {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Annotates the arcs from `from` to `to`, returning the delays this replaces.
    pub fn insert(&mut self, from: K, to: K, delays: ArcDelays) -> Option<ArcDelays> {
        self.arcs.insert((from, to), delays)
    }

    /// The annotation of the arcs from `from` to `to`.
    #[must_use]
    pub fn get(&self, from: K, to: K) -> Option<&ArcDelays> {
        self.arcs.get(&(from, to))
    }

    /// The number of annotated `(from, to)` pairs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.arcs.len()
    }

    /// True without any annotation.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.arcs.is_empty()
    }

    /// The annotations as `((from, to), delays)` in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&(K, K), &ArcDelays)> {
        self.arcs.iter()
    }

    /// The same annotations with every key mapped by `key`, failing on its first error.
    pub fn map_keys<J: Ord + Copy, E>(
        &self,
        mut key: impl FnMut(K) -> Result<J, E>,
    ) -> Result<DelayAnnotations<J>, E> {
        let mut out = DelayAnnotations::new();
        for (&(from, to), &delays) in &self.arcs {
            out.insert(key(from)?, key(to)?, delays);
        }
        Ok(out)
    }
}

const NO_SLOT: u32 = u32::MAX;
const NAMED_UNKNOWN: usize = 3;

/// The annotations of one corner resolved onto the arcs and launch arcs of a [`TimingGraph`]
/// (`STA-REQ-0901`); empty without annotations.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedAnnotations {
    arc_slot: Vec<u32>,
    launch_slot: Vec<u32>,
    values: Vec<ArcDelays>,
}

impl ResolvedAnnotations {
    /// Resolves `annotations` of corner `corner` against `graph`: every entry must name the ends
    /// of at least one propagation or launch arc, enabled or disabled, else `T0091`
    /// (`STA-REQ-0901`).
    pub fn resolve(
        graph: &TimingGraph,
        annotations: &DelayAnnotations<NodeId>,
        corner: &str,
    ) -> Result<Self, Diag> {
        if annotations.is_empty() {
            return Ok(Self::default());
        }
        let slot_of: BTreeMap<(NodeId, NodeId), u32> = annotations
            .iter()
            .enumerate()
            .map(|(slot, (&ends, _))| (ends, slot as u32))
            .collect();
        let mut found = vec![false; annotations.len()];
        let mut mark = |ends: (NodeId, NodeId)| match slot_of.get(&ends) {
            Some(&slot) => {
                found[slot as usize] = true;
                slot
            }
            None => NO_SLOT,
        };
        let arc_slot: Vec<u32> = graph.arcs().iter().map(|a| mark((a.src, a.dst))).collect();
        let launch_slot: Vec<u32> = graph
            .launches()
            .iter()
            .map(|l| mark((l.clock_pin, l.out_pin)))
            .collect();
        let unknown: Vec<(NodeId, NodeId)> = annotations
            .iter()
            .zip(&found)
            .filter(|&(_, &found)| !found)
            .map(|((&ends, _), _)| ends)
            .collect();
        if !unknown.is_empty() {
            return Err(no_arc_error(corner, &unknown));
        }
        Ok(Self {
            arc_slot,
            launch_slot,
            values: annotations.iter().map(|(_, &delays)| delays).collect(),
        })
    }

    /// True without any annotated arc.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Annotates the graph arcs `arcs` and the launch arcs `launches` of `graph`, the arcs of one
    /// `(from, to)` entry, with `delays`, replacing their earlier annotation (`STA-REQ-0907`).
    pub fn set(&mut self, graph: &TimingGraph, arcs: &[u32], launches: &[u32], delays: ArcDelays) {
        if self.arc_slot.is_empty() {
            self.arc_slot = vec![NO_SLOT; graph.arcs().len()];
            self.launch_slot = vec![NO_SLOT; graph.launches().len()];
        }
        let earlier = arcs
            .iter()
            .map(|&a| self.arc_slot[a as usize])
            .chain(launches.iter().map(|&l| self.launch_slot[l as usize]))
            .find(|&slot| slot != NO_SLOT);
        let slot = match earlier {
            Some(slot) => {
                self.values[slot as usize] = delays;
                slot
            }
            None => {
                self.values.push(delays);
                (self.values.len() - 1) as u32
            }
        };
        for &a in arcs {
            self.arc_slot[a as usize] = slot;
        }
        for &l in launches {
            self.launch_slot[l as usize] = slot;
        }
    }

    /// The annotation of graph arc `arc`.
    #[must_use]
    pub fn arc(&self, arc: u32) -> Option<&ArcDelays> {
        self.slot(&self.arc_slot, arc as usize)
    }

    /// The annotation of launch arc `launch` ([`TimingGraph::launches`]).
    #[must_use]
    pub fn launch(&self, launch: usize) -> Option<&ArcDelays> {
        self.slot(&self.launch_slot, launch)
    }

    fn slot(&self, slots: &[u32], index: usize) -> Option<&ArcDelays> {
        match slots.get(index) {
            Some(&slot) if slot != NO_SLOT => Some(&self.values[slot as usize]),
            _ => None,
        }
    }
}

pub(crate) fn no_arc_error(corner: &str, unknown: &[(NodeId, NodeId)]) -> Diag {
    let first: Vec<String> = unknown
        .iter()
        .take(NAMED_UNKNOWN)
        .map(|(from, to)| format!("node {} -> node {}", from.0, to.0))
        .collect();
    Diag::error(
        "T0091",
        format!(
            "corner '{corner}': {} delay annotations name no timing arc, first {} \
             (STA-REQ-0901)",
            unknown.len(),
            first.join(", ")
        ),
    )
}

/// The propagation arcs and launch arcs of a [`TimingGraph`], enabled or disabled, by their end
/// nodes, so that a delta resolves an entry without a pass over the graph (`STA-REQ-0908`).
#[derive(Debug, Clone)]
pub struct ArcEnds {
    arcs: Vec<(NodeId, NodeId, u32)>,
    launches: Vec<(NodeId, NodeId, u32)>,
}

impl ArcEnds {
    /// The arcs and launch arcs of `graph` by their ends.
    #[must_use]
    pub fn new(graph: &TimingGraph) -> Self {
        let mut arcs: Vec<(NodeId, NodeId, u32)> = graph
            .arcs()
            .iter()
            .enumerate()
            .map(|(i, a)| (a.src, a.dst, i as u32))
            .collect();
        let mut launches: Vec<(NodeId, NodeId, u32)> = graph
            .launches()
            .iter()
            .enumerate()
            .map(|(i, l)| (l.clock_pin, l.out_pin, i as u32))
            .collect();
        arcs.sort_unstable();
        launches.sort_unstable();
        Self { arcs, launches }
    }

    /// The graph arcs from `from` to `to`, increasing.
    #[must_use]
    pub fn arcs(&self, from: NodeId, to: NodeId) -> Vec<u32> {
        Self::between(&self.arcs, from, to)
    }

    /// The launch arcs from the clock pin `from` to the output `to`, increasing.
    #[must_use]
    pub fn launches(&self, from: NodeId, to: NodeId) -> Vec<u32> {
        Self::between(&self.launches, from, to)
    }

    fn between(sorted: &[(NodeId, NodeId, u32)], from: NodeId, to: NodeId) -> Vec<u32> {
        let first = sorted.partition_point(|&(f, t, _)| (f, t) < (from, to));
        sorted[first..]
            .iter()
            .take_while(|&&(f, t, _)| (f, t) == (from, to))
            .map(|&(_, _, i)| i)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_finite_delays_are_rejected() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = ArcDelays::uniform(0.1, bad).expect_err("STA-REQ-0900");
            assert_eq!(err.code, "T0090");
        }
        let d = ArcDelays::uniform(0.25, 0.5).expect("finite");
        for from in Tr::ALL {
            for to in Tr::ALL {
                assert_eq!(d.delay(from, to, An::Early), 0.25);
                assert_eq!(d.delay(from, to, An::Late), 0.5);
            }
        }
    }
}
