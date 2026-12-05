// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! SPEF coupling and timing-window-dependent Miller load adjustment.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io::BufRead,
};

use rusteda_core::diag::Diag;
use serde::{Deserialize, Serialize};

use crate::engine::{
    analysis::ResourceLimits,
    delay::wire::WireModel,
    graph::TimingGraph,
    input::{NetTarget, NetlistView, constr::CompiledConstraints},
    prop::{lower::LoweredResult, tags::TagTable},
    types::{An, NetRow, NodeId, Tr},
};

#[derive(Debug, Clone, PartialEq)]
struct Coupling {
    nets: [String; 2],
    nodes: [String; 2],
    cap_pf: f64,
    grounded_pf: [f64; 2],
}

/// Physical, undirected inter-net capacitors, with both SPEF orientations deduplicated.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpefCouplings {
    edges: Vec<Coupling>,
}

impl SpefCouplings {
    /// Aggregate coupling for each ordered pair of victim and aggressor nets, in pF.
    pub fn pairs(&self) -> BTreeMap<(&str, &str), f64> {
        let mut pairs = BTreeMap::new();
        for edge in &self.edges {
            for i in 0..2 {
                *pairs
                    .entry((edge.nets[i].as_str(), edge.nets[1 - i].as_str()))
                    .or_insert(0.0) += edge.cap_pf;
            }
        }
        pairs
    }

    pub(crate) fn estimated_state_bytes(&self) -> u64 {
        self.edges
            .iter()
            .map(|edge| {
                160 + edge
                    .nets
                    .iter()
                    .chain(&edge.nodes)
                    .map(|name| name.len() as u64)
                    .sum::<u64>()
            })
            .sum()
    }
}

pub(super) fn error(message: impl Into<String>) -> Diag {
    Diag::error("T0081", message)
}

/// Reads a raw SPEF stream. Standard numbered *CAP records and the explicit
/// `*C id node node capacitance` spelling are both supported.
pub fn extract_spef_couplings(
    mut reader: impl BufRead,
    limits: &ResourceLimits,
) -> Result<SpefCouplings, Diag> {
    let mut bytes = 0u64;
    let mut line = Vec::new();
    let mut scale = None;
    let mut map = BTreeMap::new();
    let mut owners = BTreeMap::new();
    let mut nets = BTreeSet::new();
    let mut raw = Vec::new();
    let mut section = "";
    let mut net = String::new();
    let mut delimiter = ':';
    let mut lineno = 0;
    while read_line(&mut reader, &mut line, &mut bytes, limits)? {
        lineno += 1;
        let err = |message: &str| error(format!("SPEF line {lineno}: {message}"));
        let text = std::str::from_utf8(&line).map_err(|_| err("invalid UTF-8"))?;
        let tokens = tokenize(text).map_err(err)?;
        let mut fields = tokens.iter().map(Cow::as_ref);
        let Some(first) = fields.next() else { continue };
        match first {
            "*C_UNIT" => {
                let value = fields.next().and_then(|v| v.parse::<f64>().ok());
                let unit = match fields.next() {
                    Some("PF") => 1.0,
                    Some("FF") => 0.001,
                    _ => return Err(err("unsupported capacitance unit")),
                };
                scale = value
                    .map(|v| v * unit)
                    .filter(|v| v.is_finite() && *v > 0.0);
            }
            "*DELIMITER" => {
                delimiter = fields
                    .next()
                    .and_then(|d| d.chars().next())
                    .ok_or_else(|| err("missing delimiter"))?;
            }
            "*NAME_MAP" => section = "names",
            "*PORTS" | "*RES" | "*END" => section = "",
            "*D_NET" => {
                section = "";
                net = expand(fields.next().ok_or_else(|| err("missing net name"))?, &map)?;
                nets.insert(net.clone());
            }
            "*CONN" => section = "conn",
            "*CAP" => section = "cap",
            "*I" | "*P" if section == "conn" => {
                let name = expand(
                    fields
                        .next()
                        .ok_or_else(|| err("missing connection name"))?,
                    &map,
                )?;
                owners.insert(name, net.clone());
            }
            key if section == "names"
                && key
                    .strip_prefix('*')
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) =>
            {
                let name = fields.next().ok_or_else(|| err("missing mapped name"))?;
                if map
                    .insert(key.to_owned(), name.trim_matches('"').to_owned())
                    .is_some()
                {
                    return Err(err("duplicate name map entry"));
                }
            }
            key if section == "cap" && (key == "*C" || key.bytes().all(|b| b.is_ascii_digit())) => {
                if key == "*C" && fields.next().is_none_or(|id| id.parse::<u64>().is_err()) {
                    return Err(err("invalid coupling id"));
                }
                let Some(a) = fields.next() else {
                    return Err(err("missing capacitance node"));
                };
                let Some(b) = fields.next() else {
                    return Err(err("missing capacitance value"));
                };
                let Some(c) = fields.next().filter(|v| !v.starts_with("//")) else {
                    continue;
                };
                if fields.next().is_some_and(|f| !f.starts_with("//")) {
                    return Err(err("invalid coupling record"));
                }
                let cap = c
                    .parse::<f64>()
                    .ok()
                    .zip(scale)
                    .map(|(c, unit)| c * unit)
                    .filter(|c| c.is_finite() && *c >= 0.0)
                    .ok_or_else(|| err("invalid coupling capacitance"))?;
                if raw.len() >= limits.max_coupling_records {
                    return Err(err("coupling record limit exceeded"));
                }
                let a = expand(a, &map)?;
                let b = expand(b, &map)?;
                raw.push((net.clone(), [a, b], cap));
            }
            _ => {}
        }
        if nets
            .len()
            .saturating_add(owners.len())
            .saturating_add(map.len())
            > limits.max_spef_names
        {
            return Err(err("SPEF name table limit exceeded"));
        }
    }

    let owner = |node: &str| -> Option<&str> {
        owners
            .get(node)
            .map(String::as_str)
            .or_else(|| nets.get(node).map(String::as_str))
            .or_else(|| {
                split_node(node, delimiter)
                    .and_then(|name| nets.get(name))
                    .map(String::as_str)
            })
    };
    let mut edges = BTreeMap::<[String; 2], Coupling>::new();
    for (net, mut nodes, cap) in raw {
        nodes.sort();
        let a = owner(&nodes[0])
            .ok_or_else(|| error(format!("coupling node '{}' has no SPEF net", nodes[0])))?;
        let b = owner(&nodes[1])
            .ok_or_else(|| error(format!("coupling node '{}' has no SPEF net", nodes[1])))?;
        if a == b || cap == 0.0 {
            continue;
        }
        let side = if a == net {
            0
        } else if b == net {
            1
        } else {
            return Err(error(format!(
                "coupling is outside both endpoint nets in '{net}'"
            )));
        };
        let edge = edges.entry(nodes.clone()).or_insert_with(|| Coupling {
            nets: [a.to_owned(), b.to_owned()],
            nodes,
            cap_pf: 0.0,
            grounded_pf: [0.0; 2],
        });
        edge.grounded_pf[side] += cap;
        edge.cap_pf = edge.grounded_pf[0].max(edge.grounded_pf[1]);
        if !edge.cap_pf.is_finite() {
            return Err(error("coupling capacitance overflow"));
        }
    }
    Ok(SpefCouplings {
        edges: edges.into_values().collect(),
    })
}

fn split_node(value: &str, delimiter: char) -> Option<&str> {
    let mut last = None;
    let mut escaped = false;
    for (i, c) in value.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == delimiter {
            last = Some(i);
        }
    }
    last.map(|i| &value[..i])
}

fn expand(value: &str, map: &BTreeMap<String, String>) -> Result<String, Diag> {
    if value.starts_with('*') {
        let n = 1 + value.bytes().skip(1).take_while(u8::is_ascii_digit).count();
        let key = &value[..n];
        let name = map
            .get(key)
            .ok_or_else(|| error(format!("unknown SPEF name map entry '{key}'")))?;
        return Ok(format!("{name}{}", &value[n..]));
    }
    Ok(value.to_string())
}

/// Like the SPEF binder, keep escaped characters in names for canonicalization.
fn tokenize(text: &str) -> Result<Vec<Cow<'_, str>>, &'static str> {
    if !text.contains(['"', '\\']) {
        let clean = text.split_once("//").map_or(text, |(prefix, _)| prefix);
        return Ok(clean.split_whitespace().map(Cow::Borrowed).collect());
    }
    let mut words = Vec::new();
    let mut chars = text.chars().peekable();
    let mut token = String::new();
    let (mut quote, mut escape) = (false, false);
    while let Some(c) = chars.next() {
        if escape {
            token.push(c);
            escape = false;
        } else if c == '\\' {
            token.push(c);
            escape = true;
        } else if c == '"' {
            quote = !quote;
        } else if !quote && c == '/' && chars.peek() == Some(&'/') {
            break;
        } else if !quote && c.is_whitespace() {
            if !token.is_empty() {
                words.push(Cow::Owned(std::mem::take(&mut token)));
            }
        } else {
            token.push(c);
        }
    }
    if quote || escape {
        return Err("unterminated SPEF quote or escape");
    }
    if !token.is_empty() {
        words.push(Cow::Owned(token));
    }
    Ok(words)
}

fn read_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    total: &mut u64,
    limits: &ResourceLimits,
) -> Result<bool, Diag> {
    line.clear();
    loop {
        let buffer = reader
            .fill_buf()
            .map_err(|e| error(format!("read SPEF coupling: {e}")))?;
        if buffer.is_empty() {
            return Ok(!line.is_empty());
        }
        let newline = buffer.iter().position(|&b| b == b'\n');
        let n = newline.map_or(buffer.len(), |i| i + 1);
        *total = total.saturating_add(n as u64);
        if *total > limits.max_spef_bytes
            || line
                .len()
                .saturating_add(n - usize::from(newline.is_some()))
                > limits.max_line_bytes
        {
            return Err(error("SPEF coupling input budget exceeded"));
        }
        line.extend_from_slice(&buffer[..n]);
        reader.consume(n);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

/// One victim's estimated SI delay and voltage disturbance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrosstalkReport {
    pub victim_net: String,
    pub aggressor_nets: Vec<String>,
    pub total_coupling_pf: f64,
    pub delta_delay_late_ns: f64,
    pub delta_delay_early_ns: f64,
    pub glitch_peak_v: f64,
}

/// Capacitive corrections relative to the couplings already grounded by the SPEF reader.
pub(crate) type CapAdjustments = BTreeMap<String, BTreeMap<String, [f64; 4]>>;

#[derive(Debug)]
pub(crate) struct SiNetwork {
    edges: Vec<(Coupling, [Option<NodeId>; 2])>,
    probes: BTreeSet<NodeId>,
    victims: BTreeMap<NetRow, Victim>,
}

#[derive(Debug, Default)]
struct Victim {
    aggressors: BTreeSet<NetRow>,
    cap_pf: f64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Window {
    lo: f64,
    hi: f64,
    slew: f64,
}

pub(crate) type Windows = BTreeMap<NodeId, [Option<Window>; 2]>;

impl SiNetwork {
    pub(crate) fn bind(
        couplings: &SpefCouplings,
        data: &rusteda_formats::spef::Spef,
        view: &NetlistView<'_>,
    ) -> Result<Self, Diag> {
        let mut rows = BTreeMap::new();
        for i in 0..view.num_nets() {
            let raw = NetRow(i as u32);
            if let NetTarget::Net(net) = view.resolve_net(raw) {
                rows.insert(view.net_name_str(raw).into_owned(), net);
            }
        }
        let pins: BTreeMap<_, _> = (0..view.num_nodes())
            .map(|i| {
                let node = NodeId(i as u32);
                (view.node_name_str(node).into_owned(), node)
            })
            .collect();
        let mut result = Self {
            edges: Vec::new(),
            probes: BTreeSet::new(),
            victims: BTreeMap::new(),
        };
        for edge in &couplings.edges {
            let row = |i: usize| {
                let name = super::spef::canonical(&edge.nets[i], data, false);
                rows.get(&name)
                    .copied()
                    .ok_or_else(|| error(format!("coupled net '{name}' is absent from netlist")))
            };
            let pair = [row(0)?, row(1)?];
            if pair[0] == pair[1] {
                continue;
            }
            for i in 0..2 {
                let victim = result.victims.entry(pair[i]).or_default();
                victim.aggressors.insert(pair[1 - i]);
                victim.cap_pf += edge.cap_pf;
            }
            let probes = std::array::from_fn(|i| {
                let name = super::spef::canonical(&edge.nodes[i], data, true);
                pins.get(&name)
                    .copied()
                    .filter(|&node| view.node_net(node) == NetTarget::Net(pair[i]))
                    .or_else(|| view.drivers(pair[i]).first().copied())
            });
            result.probes.extend(probes.into_iter().flatten());
            result.edges.push((edge.clone(), probes));
        }
        Ok(result)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub(crate) fn window_probes(&self) -> usize {
        self.probes.len()
    }

    pub(crate) fn windows(
        &self,
        graph: &TimingGraph,
        constraints: &CompiledConstraints,
        tags: &TagTable,
        timing: &LoweredResult,
    ) -> Windows {
        self.probes
            .iter()
            .map(|&node| {
                let windows = Tr::ALL.map(|tr| {
                    let bound = |an| {
                        tags.iter()
                            .map(|(tid, tag)| {
                                timing.arrival(graph, node, tid.index(), tr, an)
                                    + constraints.clocks[tag.clock.index()].waveform_ns
                                        [tag.edge.index()]
                            })
                            .filter(|v| v.is_finite())
                            .reduce(|a, b| an.merge(a, b))
                    };
                    let earliest = bound(An::Early);
                    let latest = bound(An::Late);
                    let lo = earliest.or(latest)?;
                    let hi = latest.or(earliest)?;
                    let slew = timing.slew(graph, node, tr, An::Late).max(1e-6);
                    Some(Window {
                        lo: lo.min(hi) - slew / 2.0,
                        hi: lo.max(hi) + slew / 2.0,
                        slew,
                    })
                });
                (node, windows)
            })
            .collect()
    }

    pub(crate) fn adjustments(&self, windows: Option<&Windows>) -> CapAdjustments {
        let mut adjustments = CapAdjustments::new();
        for (edge, pair) in &self.edges {
            for i in 0..2 {
                let cap = adjustments
                    .entry(edge.nets[i].clone())
                    .or_default()
                    .entry(edge.nodes[i].clone())
                    .or_insert([0.0; 4]);
                for tr in Tr::ALL {
                    for an in An::ALL {
                        let aggressor_tr = if an == An::Late { tr.opposite() } else { tr };
                        let k = windows
                            .and_then(|w| {
                                Some(overlap(
                                    w[&pair[i]?][tr.index()]?,
                                    w[&pair[1 - i]?][aggressor_tr.index()]?,
                                ))
                            })
                            .unwrap_or(0.0);
                        let miller = if an == An::Late { 1.0 + k } else { 1.0 - k };
                        cap[tr.index() * 2 + an.index()] +=
                            miller * edge.cap_pf - edge.grounded_pf[i];
                    }
                }
            }
        }
        adjustments
    }

    pub(crate) fn reports(
        &self,
        view: &NetlistView<'_>,
        base_wire: &impl WireModel,
        graph: &TimingGraph,
        base: &LoweredResult,
        final_timing: &LoweredResult,
        tags: &TagTable,
        voltage: f64,
    ) -> Vec<CrosstalkReport> {
        let mut reports = Vec::with_capacity(self.victims.len());
        for (&net, victim) in &self.victims {
            let Some(&driver) = view.drivers(net).first() else {
                continue;
            };
            let mut late = 0.0_f64;
            let mut early = 0.0_f64;
            let mut tau = 0.0_f64;
            for &sink in view.loads(net) {
                for tr in Tr::ALL {
                    for an in An::ALL {
                        tau = tau.max(base_wire.elmore(sink, tr, an).unwrap_or(0.0));
                        for (tid, _) in tags.iter() {
                            let before = base.predecessor(graph, driver, tid.index(), tr, an);
                            let after =
                                final_timing.predecessor(graph, driver, tid.index(), tr, an);
                            let (origin, origin_tr) = if before == after {
                                before.unwrap_or((driver, tr))
                            } else {
                                (driver, tr)
                            };
                            // Include the change in driver delay when both paths use the
                            // same upstream pin. Subtract that pin to exclude earlier victims.
                            let span = |prop: &LoweredResult, sink: NodeId| {
                                prop.arrival(graph, sink, tid.index(), tr, an)
                                    - prop.arrival(graph, origin, tid.index(), origin_tr, an)
                            };
                            let d = span(final_timing, sink) - span(base, sink);
                            if d.is_finite() {
                                if an == An::Late {
                                    late = late.max(d);
                                } else {
                                    early = early.min(d);
                                }
                            }
                        }
                    }
                }
            }
            let cap = base_wire
                .physical_load(net, Tr::Rise, An::Late)
                .map_or(victim.cap_pf, |load| load.total())
                .max(victim.cap_pf);
            let slew = victim
                .aggressors
                .iter()
                .filter_map(|&agg| view.drivers(agg).first().copied())
                .flat_map(|node| Tr::ALL.map(|tr| base.slew(graph, node, tr, An::Late)))
                .filter(|&s| s.is_finite())
                .fold(0.0, f64::max);
            let bump = if tau > 0.0 {
                -(-slew / tau).exp_m1()
            } else {
                1.0
            };
            reports.push(CrosstalkReport {
                victim_net: view.net_name_str(net).into_owned(),
                aggressor_nets: victim
                    .aggressors
                    .iter()
                    .map(|&n| view.net_name_str(n).into_owned())
                    .collect(),
                total_coupling_pf: victim.cap_pf,
                delta_delay_late_ns: late,
                delta_delay_early_ns: early,
                glitch_peak_v: voltage * victim.cap_pf / cap * bump,
            });
        }
        reports.sort_by(|a, b| a.victim_net.cmp(&b.victim_net));
        reports
    }
}

fn overlap(victim: Window, aggressor: Window) -> f64 {
    let shared = (victim.hi.min(aggressor.hi) - victim.lo.max(aggressor.lo)).max(0.0);
    (shared / (victim.hi - victim.lo)).clamp(0.0, 1.0) * (victim.slew / aggressor.slew).min(1.0)
}
