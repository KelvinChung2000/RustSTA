// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Static power analysis of a frozen workspace revision. Reports use watts, volts and hertz.

mod activity;
mod calc;
pub(crate) mod lib_extra;
mod logic;
pub mod rbin;
pub mod saif;
mod stream;
pub mod vcd;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::time::Instant;

use rustc_hash::FxHashMap;
use rusteda_core::job::{Ctx, Diag};
use rusteda_core::names::escape_segment;
use rusteda_core::netlist::FrozenNetlist;
use serde::Serialize;

use crate::engine::analysis::{AnalysisOptions, EngineAnalysis, WireModelOption};
use crate::engine::input::constr::{CompiledConstraints, CornerLibs};
use crate::engine::input::netview::{NetTarget, NetlistView};
use crate::engine::types::{NetRow, NodeId};

/// Allocation and traversal limits for power analysis and its file formats.
#[derive(Debug, Clone)]
pub struct PowerLimits {
    pub max_nodes: usize,
    pub max_nets: usize,
    pub max_instances: usize,
    pub max_corners: usize,
    pub max_feedback_passes: usize,
    pub max_trace_bytes: u64,
    pub max_line_bytes: usize,
    pub max_token_bytes: usize,
    pub max_name_bytes: usize,
    pub max_scope_depth: usize,
    pub max_signals: usize,
    pub max_signal_width: usize,
    pub max_liberty_files: usize,
    pub max_liberty_bytes: u64,
    pub max_rbin_bytes: usize,
}

impl Default for PowerLimits {
    fn default() -> Self {
        Self {
            max_nodes: 16_000_000,
            max_nets: 4_000_000,
            max_instances: 4_000_000,
            max_corners: 64,
            max_feedback_passes: 16,
            max_trace_bytes: 1 << 40,
            max_line_bytes: 4 << 20,
            max_token_bytes: 1 << 20,
            max_name_bytes: 16 << 10,
            max_scope_depth: 64,
            max_signals: 8_000_000,
            max_signal_width: 1 << 16,
            max_liberty_files: 64,
            max_liberty_bytes: 512 << 20,
            max_rbin_bytes: 1 << 30,
        }
    }
}

/// Static duty and directional transition rates of a pin or net.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Activity {
    pub duty: f64,
    pub rise_hz: f64,
    pub fall_hz: f64,
}

impl Activity {
    /// Constructs symmetric rise and fall rates from the total number of transitions per second.
    pub fn from_density(duty: f64, transitions_hz: f64) -> Self {
        Self {
            duty,
            rise_hz: 0.5 * transitions_hz,
            fall_hz: 0.5 * transitions_hz,
        }
    }

    pub fn density(self) -> f64 {
        self.rise_hz + self.fall_hz
    }

    fn constant(value: bool) -> Self {
        Self::from_density(f64::from(value), 0.0)
    }

    fn inverted(self) -> Self {
        Self {
            duty: 1.0 - self.duty,
            rise_hz: self.fall_hz,
            fall_hz: self.rise_hz,
        }
    }

    fn validate(self) -> Result<(), PowerError> {
        if (0.0..=1.0).contains(&self.duty)
            && self.rise_hz >= 0.0
            && self.fall_hz >= 0.0
            && self.density().is_finite()
        {
            Ok(())
        } else {
            Err(PowerError::input(
                "activity requires a duty in [0, 1] and finite nonnegative transition rates",
            ))
        }
    }
}

/// Selects the activity source. Unobserved signals are estimated by propagation.
#[derive(Debug, Clone, Default)]
pub enum ActivityInput {
    #[default]
    Vectorless,
    Vcd {
        path: PathBuf,
        scope: Option<String>,
        window: vcd::Window,
    },
    Saif {
        path: PathBuf,
    },
}

/// Activity defaults, overrides and supplemental Liberty files for an analysis.
#[derive(Debug, Clone)]
pub struct PowerOptions {
    /// Primary input transitions per cycle of the fastest SDC clock. Without a clock, the
    /// reference period is one time unit of the first Liberty library of each corner.
    pub input_activity: f64,
    pub input_duty: f64,
    pub activity: ActivityInput,
    /// Explicit annotations take precedence over waveform data and vectorless estimates.
    /// Use the revision's raw or canonical net rows and timing node ids.
    pub net_overrides: BTreeMap<NetRow, Activity>,
    pub pin_overrides: BTreeMap<NodeId, Activity>,
    /// Raw Liberty files matched to the compiled libraries by their Liberty library names.
    pub liberty_paths: Vec<PathBuf>,
    pub hierarchy: bool,
    pub limits: PowerLimits,
}

impl Default for PowerOptions {
    fn default() -> Self {
        Self {
            input_activity: 0.1,
            input_duty: 0.5,
            activity: ActivityInput::Vectorless,
            net_overrides: BTreeMap::new(),
            pin_overrides: BTreeMap::new(),
            liberty_paths: Vec::new(),
            hierarchy: false,
            limits: PowerLimits::default(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PowerError {
    #[error("{0}")]
    Input(String),
    #[error("power resource limit exceeded: {0}")]
    Limit(&'static str),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("timing preparation for power analysis failed")]
    Timing(Vec<Diag>),
}

impl PowerError {
    fn input(message: impl Into<String>) -> Self {
        Self::Input(message.into())
    }
}

/// Components of power in watts. Characterized internal energy may be signed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Power {
    pub internal_w: f64,
    pub switching_w: f64,
    pub leakage_w: f64,
    pub total_w: f64,
}

impl Power {
    fn new(internal_w: f64, switching_w: f64, leakage_w: f64) -> Self {
        Self {
            internal_w,
            switching_w,
            leakage_w,
            total_w: internal_w + switching_w + leakage_w,
        }
    }

    fn add(&mut self, other: Self) {
        *self = Self::new(
            self.internal_w + other.internal_w,
            self.switching_w + other.switching_w,
            self.leakage_w + other.leakage_w,
        );
    }

    fn values(self) -> [f64; 4] {
        [
            self.internal_w,
            self.switching_w,
            self.leakage_w,
            self.total_w,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerGroup {
    Sequential,
    Combinational,
    Clock,
    Macro,
    Pad,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct GroupPowerSummary {
    pub sequential: Power,
    pub combinational: Power,
    pub clock: Power,
    #[serde(rename = "macro")]
    pub macro_cells: Power,
    pub pad: Power,
    pub total: Power,
}

impl GroupPowerSummary {
    fn add(&mut self, group: PowerGroup, power: Power) {
        let row = match group {
            PowerGroup::Sequential => &mut self.sequential,
            PowerGroup::Combinational => &mut self.combinational,
            PowerGroup::Clock => &mut self.clock,
            PowerGroup::Macro => &mut self.macro_cells,
            PowerGroup::Pad => &mut self.pad,
        };
        row.add(power);
        self.total.add(power);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InstancePower {
    pub name: String,
    pub cell: String,
    pub group: PowerGroup,
    #[serde(flatten)]
    pub power: Power,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HierarchyPower {
    pub name: String,
    pub instance_count: usize,
    pub groups: GroupPowerSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CornerPowerReport {
    pub corner: String,
    pub nominal_voltage_v: f64,
    pub total_internal_w: f64,
    pub total_switching_w: f64,
    pub total_leakage_w: f64,
    pub total_power_w: f64,
    /// Number of rules still queued when the feedback pass limit was reached.
    pub unsettled_feedback: usize,
    pub groups: GroupPowerSummary,
    /// Leaf instances in canonical name order.
    pub instances: Vec<InstancePower>,
    /// Inclusive power of each named hierarchy, in canonical name order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hierarchy: Vec<HierarchyPower>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PowerReport {
    pub corners: Vec<CornerPowerReport>,
    pub activity_source: &'static str,
    pub annotated_nets: usize,
    pub wall_ms: f64,
}

/// Runs power analysis on the selected corners, using timing-computed slews and net capacitance.
/// Each corner uses its own Liberty functions and power models. Automatic power analysis uses
/// extracted parasitics or an explicitly configured SDC wire-load model. Otherwise the load
/// consists of Liberty pin capacitance and explicit SDC loads.
pub fn analyze_power<'a>(
    netlist: &'a FrozenNetlist<'a>,
    corners: &[CornerLibs<'_>],
    constraints: CompiledConstraints,
    timing: &AnalysisOptions,
    options: &PowerOptions,
) -> Result<PowerReport, PowerError> {
    let start = Instant::now();
    if netlist
        .pin_net
        .len()
        .saturating_add(netlist.port_bit_net.len())
        > options.limits.max_nodes
        || netlist.nets.len() > options.limits.max_nets
        || netlist.instances.len() > options.limits.max_instances
        || corners.len() > options.limits.max_corners
    {
        return Err(PowerError::Limit("design size or corner count"));
    }
    Activity::from_density(options.input_duty, options.input_activity).validate()?;
    for &activity in options
        .net_overrides
        .values()
        .chain(options.pin_overrides.values())
    {
        activity.validate()?;
    }

    let mut timing = timing.clone();
    if matches!(timing.wire_model, WireModelOption::Auto)
        && timing.parasitics.is_empty()
        && constraints.wire_load.models.is_empty()
        && constraints.wire_load.selection_groups.is_empty()
        && constraints.wire_load.mode.is_none()
    {
        timing.wire_model = WireModelOption::Ideal;
    }
    let analysis = EngineAnalysis::analyze(netlist, corners, constraints, &timing, Ctx::NONE)
        .map_err(PowerError::Timing)?;
    let (activity_source, measured) = read_activity(&analysis.netview, options)?;
    let extras = lib_extra::read_files(
        &options.liberty_paths,
        corners,
        &analysis.netview,
        &options.limits,
    )?;
    let shared_state = corners
        .first()
        .map(|first| calc::prepare_activity(&analysis, first.libs, &measured, options))
        .transpose()?;
    use rayon::prelude::*;
    let corners = analysis
        .corners
        .par_iter()
        .zip(corners.par_iter())
        .map(|(timing_corner, corner)| {
            calc::corner(
                &analysis,
                timing_corner,
                corner.libs,
                &extras,
                &measured,
                shared_state.as_ref(),
                options,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PowerReport {
        corners,
        activity_source,
        annotated_nets: measured.len(),
        wall_ms: start.elapsed().as_secs_f64() * 1_000.0,
    })
}

fn read_activity(
    netview: &NetlistView<'_>,
    options: &PowerOptions,
) -> Result<(&'static str, BTreeMap<NetRow, Activity>), PowerError> {
    let path = match &options.activity {
        ActivityInput::Vectorless => return Ok(("vectorless", BTreeMap::new())),
        ActivityInput::Vcd { path, .. } | ActivityInput::Saif { path } => path,
    };
    let load = || {
        let reader = BufReader::new(File::open(path)?);
        let mut names = FxHashMap::default();
        for index in 0..netview.num_nets() {
            let raw = NetRow(index as u32);
            if let NetTarget::Net(net) = netview.resolve_net(raw) {
                names.insert(netview.net_name_str(raw), net);
            }
        }
        let top = netview.module_name();
        let top_prefix = format!("{}/", escape_segment(top));
        let resolve = |name: &str| {
            names
                .get(name)
                .copied()
                .or_else(|| names.get(name.strip_prefix(&top_prefix)?).copied())
        };
        match &options.activity {
            ActivityInput::Vcd { scope, window, .. } => {
                let activity =
                    vcd::read(reader, scope.as_deref(), *window, &options.limits, resolve)?;
                Ok(("vcd", activity))
            }
            ActivityInput::Saif { .. } => {
                let activity = saif::read(reader, top, &options.limits, resolve)?;
                Ok(("saif", activity))
            }
            ActivityInput::Vectorless => unreachable!(),
        }
    };
    let (source, activity) = load()
        .map_err(|error: PowerError| PowerError::input(format!("{}: {error}", path.display())))?;
    if activity.is_empty() {
        return Err(PowerError::input(format!(
            "{} contains no signals that match the revision's nets",
            path.display()
        )));
    }
    Ok((source, activity))
}
