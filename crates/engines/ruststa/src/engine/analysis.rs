// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! The orchestrator: an analysis of every corner of a revision (owner: E5, from E0).
//!
//! An analysis reads the revision's netlist, libraries and constraints through the views of
//! [`input`](super::input), builds the timing graph of [`graph`](super::graph) once, and runs per
//! corner the delay calculation of [`delay`](super::delay), the forward propagation through the
//! compute timing task, the checks and the backward pass of [`prop`](super::prop), and the path
//! search of [`paths`](super::paths). Graph and constraints are shared by the corners; libraries,
//! loads and propagation state belong to one corner. The orchestrator wires every seam: the wire
//! model, the gate delay, derates, the clock model, CPPR and the exception state machine.

use crate::engine::delay::annotate::{DelayAnnotations, ResolvedAnnotations};
use crate::engine::delay::spef::{ParasiticInput, Spef};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rustc_hash::FxHashMap;
use rusteda_core::diag::Severity;
use rusteda_core::job::{Ctx, Diag, Event};
use rusteda_core::liberty::Library;
use rusteda_core::netlist::FrozenNetlist;
use rusteda_formats::sdc::AnalysisType;

use crate::engine::delay::load::{NetLoadOverrides, NetLoads};
use crate::engine::delay::lut::RangeTracker;
use crate::engine::delay::wire::{Ideal, ResolvedWireModel, WireloadConfig};
use crate::engine::graph::TimingGraph;
use crate::engine::graph::constants::ConstantPropagation;
use crate::engine::incr::{NodeMapping, PriorAnalysis, into_owned_lowered, propagate_forward_cone};
use crate::engine::input::constr::{CompiledConstraints, CornerLibs, ExceptionKind};
use crate::engine::input::libview::TimingLib;
use crate::engine::input::{NetTarget, NetlistView};
use crate::engine::limits::{
    ClockLimitScope, CornerLimits, DEFAULT_MAX_LIMIT_ROWS, LimitInputs, PulseRules,
    StaticTransitions, check_corner_limits, static_transitions,
};
use crate::engine::prop::backward::BackwardPass;
use crate::engine::prop::checks::evaluate_all_checks;
use crate::engine::prop::clocks::ClockModel;
use crate::engine::prop::clocks::ideal::IdealClockModel;
use crate::engine::prop::cppr::NoCppr;
use crate::engine::prop::endpoints::{CornerEndpoints, EndpointRecord};
use crate::engine::prop::exceptions::ExceptionContext;
use crate::engine::prop::gating::{ClockGatingSite, discover_gating_sites};
use crate::engine::prop::latch::{
    LatchSlewTables, add_latch_gq_slew_tables, build_latch_tag_maps, lower_corner_with_derates,
};
use crate::engine::prop::lower::{
    self, ArcTagMaps, BackendKind, LoweredCorner, LoweredResult, NodeOrdered, Precision,
    TimingValues,
};
use crate::engine::prop::relation::RelationTable;
use crate::engine::prop::starts::{DriveCellEffect, SeededStarts, build_start_rows};
use crate::engine::prop::tags::{DEFAULT_TAG_BUDGET, TagTable};
use crate::engine::scope::{
    AnalysisScope, CornerSummary, ScopeCompleteness, ScopeExceptions, StaStatusValue, StaSummary,
    UnconstrainedCounts,
};
use crate::engine::types::{An, CornerId, NetRow, NodeId, TagId, Tr};

mod corners;
mod electrical;
mod loads;
pub use corners::lower_corners;
pub(crate) use corners::{CornerCheckInputs, CornerChecks, check_corner};
use corners::{
    CornerRun, CornerWires, analyze_one_corner, analyze_prepared_corner, parasitic_state_bytes,
    start_corner, wire_corner,
};
use loads::{build_net_load_overrides, build_wireload_config};

use electrical::check_max_transitions;

/// Policy for selecting the interconnect wire model in [`AnalysisOptions`] (`STA-REQ-0122`,
/// `STA-REQ-0125`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WireModelOption {
    /// Resolve automatically per corner: use `WireloadLumped` when SDC or the corner library
    /// selects a `wire_load` group, otherwise `Ideal` (`STA-REQ-0125`).
    #[default]
    Auto,
    /// Force `Ideal` zero-capacitance, zero-delay wires regardless of library defaults.
    Ideal,
    /// Require `WireloadLumped`, emitting `T0010` and falling back to `Ideal` if no `wire_load`
    /// group can be resolved.
    WireloadLumped,
}

/// Options controlling [`EngineAnalysis::analyze`] (`STA-REQ-0015`, `STA-REQ-0125`,
/// `STA-REQ-0400`).
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisOptions {
    /// Compute propagation backend (`Cpu`, `Gpu`, `Cuda`).
    pub backend: BackendKind,
    /// Floating-point precision of the propagation kernel (`F64` or `F32`).
    pub precision: Precision,
    /// Wire-model selection policy.
    pub wire_model: WireModelOption,
    /// Immutable extracted parasitics, each bound to one named corner (STA-REQ-0700,
    /// `STA-REQ-0820`). When it is not empty, every analyzed corner must have its own.
    pub parasitics: Vec<Arc<ParasiticInput>>,
    /// Maximum number of propagation tags per corner (`DEFAULT_TAG_BUDGET` by default).
    pub tag_budget: usize,
    /// Maximum estimated bytes of the propagation state of one corner
    /// ([`DEFAULT_MAX_STATE_BYTES`] by default; `STA-REQ-0024`).
    pub max_state_bytes: u64,
    /// Rows kept per corner and kind by the pin limit checks
    /// ([`DEFAULT_MAX_LIMIT_ROWS`] by default; `STA-REQ-0810`).
    pub max_limit_rows: usize,
    /// The rules of the pulse checks (`STA-REQ-0816`, `STA-REQ-0817`).
    pub pulse_rules: PulseRules,
    /// How the design-rule limits of a clock map to pins (`STA-REQ-0808`).
    pub clock_limits: ClockLimitScope,
    /// Whether a full analysis runs its corners at once already with one worker thread per
    /// corner, not only with two (`STA-REQ-0024`; `ruststa run --concurrent-corners`). The
    /// results are the same either way; running at once holds the states of the corners together.
    pub concurrent_corners: bool,
    /// Annotated arc delays by corner name, keyed by the [`NodeId`]s of the analyzed frozen
    /// netlist (`STA-REQ-0900`, `STA-REQ-0905`). A corner without an entry is not annotated.
    pub annotations: BTreeMap<String, Arc<DelayAnnotations<NodeId>>>,
}

/// Default limit of the propagation state of one corner: 16 GiB (`STA-REQ-0024`).
pub const DEFAULT_MAX_STATE_BYTES: u64 = 16 << 30;

/// Estimated bytes per `(node, tag)` of a corner: arrivals and predecessors in the compute state
/// and in node order, and the required times and slacks of the backward pass (`STA-REQ-0024`).
pub const STATE_BYTES_PER_NODE_TAG: u64 = 160;

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            backend: BackendKind::Cpu,
            precision: Precision::F64,
            wire_model: WireModelOption::Auto,
            parasitics: Vec::new(),
            tag_budget: DEFAULT_TAG_BUDGET,
            max_state_bytes: DEFAULT_MAX_STATE_BYTES,
            max_limit_rows: DEFAULT_MAX_LIMIT_ROWS,
            pulse_rules: PulseRules::default(),
            clock_limits: ClockLimitScope::default(),
            concurrent_corners: false,
            annotations: BTreeMap::new(),
        }
    }
}

impl AnalysisOptions {
    /// Fails with `T0092` when an annotated corner is not one of `corners` (`STA-REQ-0901`).
    pub fn check_annotated_corners(&self, corners: &[CornerLibs<'_>]) -> Result<(), Diag> {
        match self
            .annotations
            .keys()
            .find(|name| !corners.iter().any(|c| c.name == name.as_str()))
        {
            Some(name) => Err(Diag::error(
                "T0092",
                format!(
                    "delay annotations name corner '{name}', which is not analyzed (STA-REQ-0901)"
                ),
            )),
            None => Ok(()),
        }
    }

    /// The annotations of `corner` resolved against `graph` (`STA-REQ-0901`).
    pub fn resolved_annotations(
        &self,
        corner: &str,
        graph: &TimingGraph,
    ) -> Result<Arc<ResolvedAnnotations>, Diag> {
        match self.annotations.get(corner) {
            Some(annotations) => {
                ResolvedAnnotations::resolve(graph, annotations, corner).map(Arc::new)
            }
            None => Ok(Arc::default()),
        }
    }

    /// The extracted parasitics of `corner`: `None` without parasitics, an error `T0070` when the
    /// parasitics are bound to other corners only (`STA-REQ-0820`).
    pub fn parasitics_for(&self, corner: &str) -> Result<Option<&Arc<ParasiticInput>>, Diag> {
        if self.parasitics.is_empty() {
            return Ok(None);
        }
        if let Some(p) = self.parasitics.iter().find(|p| p.corner == corner) {
            return Ok(Some(p));
        }
        let bound: Vec<&str> = self.parasitics.iter().map(|p| p.corner.as_str()).collect();
        Err(Diag::error(
            "T0070",
            format!(
                "SPEF corner {} does not annotate requested corner {corner}: every analyzed corner \
                 needs its own extracted parasitics (import --spef FILE --spef-corner {corner}), \
                 or select the annotated corners with --corner (STA-REQ-0820)",
                bound.join(",")
            ),
        ))
    }

    /// Returns default options with [`WireModelOption::Ideal`].
    #[must_use]
    pub fn ideal() -> Self {
        Self {
            wire_model: WireModelOption::Ideal,
            ..Self::default()
        }
    }
}

/// How the forward propagation of the corners of an analysis runs (`STA-REQ-0601`).
#[derive(Debug, Clone, Copy)]
pub enum Propagation<'p> {
    /// Every node is evaluated (`Scope::All`).
    Full,
    /// The values of an earlier analysis are carried over by `mapping`, and only the cone of the
    /// nodes whose inputs differ from that analysis is evaluated (`Scope::Cone`,
    /// `STA-REQ-0453`).
    Cone {
        /// The earlier analysis.
        prior: &'p PriorAnalysis<'p>,
        /// The nodes of the earlier analysis that correspond to the nodes of this one.
        mapping: &'p NodeMapping,
    },
}

/// What the forward propagation of each corner of an analysis did, in corner order
/// (`STA-REQ-0601`).
#[derive(Debug, Default)]
pub struct PropagationRecord {
    /// The lowered problem of each corner, when the analysis was asked to keep it.
    pub lowered: Vec<LoweredCorner<'static>>,
    /// The required times and slacks of the pins of each corner, as its timing table records them
    /// ([`BackwardPass::for_table`]), when the analysis computed them for its table
    /// ([`KeepLowered::ForTable`]).
    pub required: Vec<BackwardPass>,
    /// The level positions whose values a cone propagation changed; `None` after a full one.
    pub changed: Vec<Option<Vec<u32>>>,
    /// The seeds of the propagation: every node for a full one.
    pub seeds: Vec<usize>,
    /// The node evaluations of the propagation.
    pub evaluated: Vec<u64>,
    /// What a delay delta re-times each corner from, when the analysis kept every lowered problem
    /// ([`KeepLowered::Full`], `STA-REQ-0909`).
    pub retime: Vec<CornerRetime>,
    /// The nodes that netlist constants and case analysis hold constant (`STA-REQ-0150`).
    pub constant: Vec<bool>,
}

/// The state of a corner before its timing checks, from which a delay delta re-times the corner
/// (`STA-REQ-0909`, `STA-REQ-0911`).
#[derive(Debug, Clone)]
pub struct CornerRetime {
    /// The exception context of the corner's setup, before the checks resolve paths in it.
    pub exceptions: ExceptionContext,
    /// The number of the corner's diagnostics that its setup gave, which lead its diagnostics.
    pub setup_diags: usize,
}

/// Which lowered problems an analysis keeps in its [`PropagationRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepLowered {
    /// None.
    No,
    /// The whole lowered problem of every corner.
    Full,
    /// None, for a caller that only builds the timing and limit tables of the analysis: every
    /// corner's lowered problem is kept only for what the table's required times read
    /// ([`LoweredCorner::retain_for_required_times`]) until the corner's checks and endpoints are
    /// built, when the corner computes those required times ([`PropagationRecord::required`])
    /// and releases it, so that no corner holds its problem while the next ones are analyzed.
    /// The corner then keeps only what its tables read ([`CornerAnalysis::retain_for_table`]):
    /// its level-ordered propagation values (`CornerAnalysis::propagated.values`) are released
    /// too, since the table reads the node-ordered ones. Its timing table is built with
    /// `build_store_from_required`, which takes the required times instead of lowering the
    /// corner again from the released check records and loads.
    ForTable,
}

impl From<bool> for KeepLowered {
    /// `true` keeps the whole problems.
    fn from(keep: bool) -> Self {
        if keep { Self::Full } else { Self::No }
    }
}

/// Compiles the library view of every corner (`STA-REQ-0017`).
pub fn compile_corner_libs(corners: &[CornerLibs<'_>]) -> Result<Vec<TimingLib>, Diag> {
    corners
        .iter()
        .map(|cl| TimingLib::from_corner(cl.name, cl.libs))
        .collect()
}

/// Complete timing analysis state of one operating corner (`STA-REQ-0015`, `STA-REQ-0226`).
#[derive(Debug, Clone)]
pub struct CornerAnalysis {
    /// Dense corner index (`0..corners.len()`).
    pub corner_id: CornerId,
    /// Corner name.
    pub corner_name: String,
    /// Compiled library view of this corner.
    pub lib: TimingLib,
    /// Active wire model resolved for this corner (`Ideal` or `WireloadLumped`).
    pub wire_model: ResolvedWireModel,
    /// Per-net capacitive loads (`pin_loads`, `driver_loads`, `totals`).
    pub net_loads: NetLoads,
    /// Ideal clock network model.
    pub clock_model: IdealClockModel,
    /// Dense propagation tag table.
    pub tags: TagTable,
    /// Timing exceptions of the corner: startpoint tags and check resolution (`STA-REQ-0271`).
    pub exceptions: ExceptionContext,
    /// Cached setup/hold relation table in integer femtoseconds.
    pub relations: RelationTable,
    /// Launch slews at sequential outputs (including latch `G -> Q` slews; `STA-REQ-0222`).
    pub launch_slews: FxHashMap<NodeId, [f64; 4]>,
    /// Per-port driving-cell effects (`STA-REQ-0218`).
    pub driving_cells: FxHashMap<NodeId, [[Option<DriveCellEffect>; 2]; 2]>,
    /// Tag-mapping records on latch `D -> Q` arcs.
    pub latch_maps: ArcTagMaps,
    /// The corner's annotated arc delays (`STA-REQ-0902`).
    pub annotations: Arc<ResolvedAnnotations>,
    /// Discovered combinational clock-gating check sites (`STA-REQ-0224`).
    pub gating_sites: Vec<ClockGatingSite>,
    /// Forward propagation results (`values` in level order, `stats`, `lower_s`).
    pub propagated: LoweredResult,
    /// Propagated arrivals, slews, and predecessors remapped into [`NodeId`] order
    /// (`0..graph.num_nodes()`).
    pub node_values: TimingValues,
    /// Aggregated endpoint records, path groups, unconstrained counts, and corner summary.
    pub endpoints: CornerEndpoints,
    /// Count of unanalyzed library arcs across instantiated cells in this corner (`STA-REQ-0017`,
    /// `STA-REQ-0015`).
    pub unanalyzed_arcs: usize,
    /// Pulse width, period and electrical design-rule checks of the corner (`STA-REQ-0806`).
    pub limits: CornerLimits,
    /// Non-fatal diagnostics (warnings and notes) emitted while analyzing this corner.
    pub diags: Vec<Diag>,
}

impl CornerAnalysis {
    /// Releases what the timing and limit tables of the corner do not read once its required
    /// times are computed ([`KeepLowered::ForTable`]): the check records (the endpoint records keep
    /// the worst of each endpoint), the net loads and the bound values of extracted parasitics.
    /// The tables read the corner's name, library view, tags, clock model, node-ordered values,
    /// endpoints, limits, wire model scope and diagnostics, which stay.
    pub fn retain_for_table(&mut self) {
        self.endpoints.release_records();
        self.net_loads = NetLoads::default();
        self.wire_model.release_bound();
    }

    /// Returns the propagated pin transition time `slew[node][tr][an]` in `ns` (`STA-REQ-0114`).
    #[inline]
    #[must_use]
    pub fn slew(&self, node: NodeId, tr: Tr, an: An) -> f64 {
        self.node_values
            .transition(node.index(), tr.index(), an.index())
    }

    /// Returns the propagated arrival time `arr[node][tag][tr][an]` in `ns`, or `An::absent(an)`
    /// when `tag` does not reach `node` with transition `tr`.
    #[inline]
    #[must_use]
    pub fn arrival(&self, node: NodeId, tag: TagId, tr: Tr, an: An) -> f64 {
        self.node_values
            .arrival(node.index(), tag.index(), tr.index(), an.index())
    }

    /// Returns the worst present `(tag, arrival_ns)` at `node` for transition `tr` and bound `an`
    /// (`min` for `An::Early`, `max` for `An::Late`), or `None` if no tag reaches `node` with `tr`.
    #[must_use]
    pub fn worst_arrival(&self, node: NodeId, tr: Tr, an: An) -> Option<(TagId, f64)> {
        let mut best: Option<(TagId, f64)> = None;
        for (tag_id, _) in self.tags.iter() {
            let a = self.arrival(node, tag_id, tr, an);
            if !an.is_present(a) {
                continue;
            }
            let replace = match best {
                None => true,
                Some((_, cur)) => an.better(a, cur),
            };
            if replace {
                best = Some((tag_id, a));
            }
        }
        best
    }

    /// Returns the total capacitive load `C_net` (in `pF`) on `net` for `(tr, an)`
    /// (`STA-REQ-0110`, `STA-REQ-0121`).
    #[inline]
    #[must_use]
    pub fn net_cap(&self, net: NetRow, tr: Tr, an: An) -> f64 {
        self.net_loads.total_cap(net, tr, an)
    }

    /// Looks up the [`EndpointRecord`] of `pin` in O(log E).
    #[inline]
    #[must_use]
    pub fn endpoint(&self, pin: NodeId) -> Option<&EndpointRecord> {
        self.endpoints.endpoints.get(&pin)
    }

    /// Returns the worst setup/recovery slack (in `ns`) at endpoint `pin`, if present.
    #[inline]
    #[must_use]
    pub fn setup_slack(&self, pin: NodeId) -> Option<f64> {
        self.endpoints.setup_slack(pin)
    }

    /// Returns the worst hold/removal slack (in `ns`) at endpoint `pin`, if present.
    #[inline]
    #[must_use]
    pub fn hold_slack(&self, pin: NodeId) -> Option<f64> {
        self.endpoints.hold_slack(pin)
    }

    /// Returns the [`CornerSummary`] of this corner.
    #[inline]
    #[must_use]
    pub fn summary(&self) -> &CornerSummary {
        &self.endpoints.summary
    }
}

/// Complete multi-corner static timing analysis of a revision (`STA-REQ-0015`, `STA-REQ-0226`).
#[derive(Debug, Clone)]
pub struct EngineAnalysis<'a> {
    /// Zero-copy netlist view shared by all corners.
    pub netview: NetlistView<'a>,
    /// Levelized timing graph shared by all corners.
    pub graph: TimingGraph,
    /// Compiled SDC constraints shared by all corners.
    pub constraints: CompiledConstraints,
    /// Per-corner timing analysis results in corner order.
    pub corners: Vec<CornerAnalysis>,
    /// Analysis scope metadata (`STA-REQ-0125`, `STA-REQ-0225`, `STA-REQ-0226`).
    pub scope: AnalysisScope,
    /// Scope completeness accounting (`STA-REQ-0225`).
    pub completeness: ScopeCompleteness,
    /// Overall revision timing summary across all corners (`STA-REQ-0226`).
    pub sta_summary: StaSummary,
    /// Revision `status.sta` record.
    pub sta_status: StaStatusValue,
    /// All non-fatal diagnostics collected across graph build, constraint compilation, and corners.
    pub diags: Vec<Diag>,
}

impl<'a> EngineAnalysis<'a> {
    /// Runs a multi-corner analysis from a [`FrozenNetlist`], corner library slices, and already
    /// compiled [`CompiledConstraints`] (`STA-REQ-0015`, `STA-REQ-0226`).
    pub fn analyze(
        netlist: &'a FrozenNetlist<'a>,
        corners: &[CornerLibs<'_>],
        constraints: CompiledConstraints,
        options: &AnalysisOptions,
        ctx: Ctx<'_>,
    ) -> Result<Self, Vec<Diag>> {
        Self::analyze_with(
            netlist,
            corners,
            None,
            constraints,
            options,
            ctx,
            Propagation::Full,
            false,
        )
        .map(|(analysis, _)| analysis)
    }

    /// [`Self::analyze`] with the corners' compiled libraries `timing_libs` (compiled from
    /// `corners` when `None`), the forward propagation `propagation`, and, with `keep_lowered`,
    /// the lowered problem of every corner kept in the returned [`PropagationRecord`]. Every value
    /// of the analysis is independent of `propagation` (`STA-REQ-0601`).
    #[allow(clippy::too_many_arguments)]
    pub fn analyze_with(
        netlist: &'a FrozenNetlist<'a>,
        corners: &[CornerLibs<'_>],
        timing_libs: Option<Vec<TimingLib>>,
        constraints: CompiledConstraints,
        options: &AnalysisOptions,
        ctx: Ctx<'_>,
        propagation: Propagation<'_>,
        keep_lowered: impl Into<KeepLowered>,
    ) -> Result<(Self, PropagationRecord), Vec<Diag>> {
        let keep_lowered = keep_lowered.into();
        if corners.is_empty() {
            return Err(vec![Diag::error(
                "T0005",
                "at least one corner with a Liberty library is required",
            )]);
        }
        if constraints
            .diags
            .iter()
            .any(|d| d.severity == Severity::Error)
        {
            return Err(constraints.diags);
        }
        options
            .check_annotated_corners(corners)
            .map_err(|d| vec![d])?;

        // Overlap GPU kernel pre-warming with shared netlist/graph/library setup (`STA-REQ-0408`).
        let (setup_res, prewarm_res) =
            lower::with_prewarm(options.backend, options.precision, || {
                build_shared_and_libs(netlist, corners, timing_libs, &constraints, ctx)
            });
        let (netview, graph, timing_libs, constant, mut all_diags) = setup_res?;
        if let Err(err) = prewarm_res {
            return Err(vec![lower::compute_error_diag(&err)]);
        }

        let mut record = PropagationRecord::default();
        let mut corner_results = Vec::with_capacity(corners.len());
        // With at least two worker threads per corner (one with `concurrent_corners`), a full
        // analysis runs its corners at once on the shared pool. Every corner is a function of the
        // shared inputs alone, and the results, records and diagnostics are collected in corner
        // order, so the analysis is the one of the corner-by-corner loop below; the first error
        // in corner order is returned.
        let threads_per_corner = if options.concurrent_corners { 1 } else { 2 };
        let concurrent = corners.len() > 1
            && rayon::current_num_threads() >= threads_per_corner * corners.len()
            && matches!(propagation, Propagation::Full);
        // Each corner's start, `None` for a corner whose setup starts from nothing. A full
        // analysis with extracted parasitics binds every corner first (at once when its corners
        // run at once), so that a parsed extraction shared by the corners, or released once
        // bound, is not kept while the first corners are analyzed. Each corner's result,
        // including an error, is taken where the corner-by-corner loop would compute it.
        let wire = |(cl, tlib): (&CornerLibs<'_>, &TimingLib)| {
            Some(wire_corner(
                cl.name,
                cl.libs,
                tlib,
                &netview,
                &constraints,
                options,
            ))
        };
        let mut starts: Vec<Option<Result<CornerWires, Diag>>> =
            if matches!(propagation, Propagation::Full) && !options.parasitics.is_empty() {
                let clock = PhaseClock::start(ctx, "bind_parasitics");
                let wired = if concurrent {
                    use rayon::prelude::*;
                    corners
                        .par_iter()
                        .zip(&timing_libs)
                        .with_max_len(1)
                        .map(wire)
                        .collect()
                } else {
                    corners.iter().zip(&timing_libs).map(wire).collect()
                };
                clock.finish();
                wired
            } else {
                corners.iter().map(|_| None).collect()
            };
        if concurrent {
            use rayon::prelude::*;
            // The propagation states of the corners that run at once fit the memory budget
            // together (`STA-REQ-0024`): each corner reserves its own once it is prepared, and a
            // corner without room left is analyzed after the others, from its preparation. The
            // reservations are never returned, so with two corners the choice does not depend on
            // which corner reserves first.
            let room = AtomicU64::new(
                options
                    .max_state_bytes
                    .saturating_sub(parasitic_state_bytes(options)),
            );
            let reserve = |bytes: u64| {
                room.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(bytes)
                })
                .is_ok()
            };
            let jobs: Vec<_> = corners
                .iter()
                .zip(timing_libs)
                .zip(starts)
                .enumerate()
                .collect();
            let clock = PhaseClock::start(ctx, "concurrent_corners");
            let done: Vec<Result<CornerRun, Diag>> = jobs
                .into_par_iter()
                .with_max_len(1)
                .map(|(idx, ((cl, tlib), start))| {
                    let corner_id = CornerId(idx as u32);
                    let clock = PhaseClock::start(ctx, "corner_setup");
                    let prep = start_corner(
                        corner_id,
                        cl.name,
                        cl.libs,
                        &tlib,
                        &netview,
                        &graph,
                        &constraints,
                        options,
                        start,
                    )?;
                    if !reserve(prep.own_state_bytes) {
                        clock.finish();
                        return Ok(CornerRun::Deferred(Box::new((tlib, prep))));
                    }
                    let mut own = PropagationRecord::default();
                    let ca = analyze_prepared_corner(
                        clock,
                        corner_id,
                        cl.name,
                        tlib,
                        &netview,
                        &graph,
                        &constant,
                        &constraints,
                        options,
                        ctx,
                        propagation,
                        keep_lowered,
                        prep,
                        &mut own,
                    )?;
                    Ok(CornerRun::Analyzed(Box::new((ca, own))))
                })
                .collect();
            clock.finish();
            for (idx, result) in done.into_iter().enumerate() {
                let (ca, own) = match result.map_err(|d| vec![d])? {
                    CornerRun::Analyzed(analyzed) => *analyzed,
                    CornerRun::Deferred(deferred) => {
                        let (tlib, prep) = *deferred;
                        let deferred_clock = PhaseClock::start(ctx, "deferred_corner");
                        let mut own = PropagationRecord::default();
                        let ca = analyze_prepared_corner(
                            PhaseClock::start(ctx, "corner_setup"),
                            CornerId(idx as u32),
                            corners[idx].name,
                            tlib,
                            &netview,
                            &graph,
                            &constant,
                            &constraints,
                            options,
                            ctx,
                            propagation,
                            keep_lowered,
                            prep,
                            &mut own,
                        )
                        .map_err(|d| vec![d])?;
                        deferred_clock.finish();
                        (ca, own)
                    }
                };
                record.lowered.extend(own.lowered);
                record.required.extend(own.required);
                record.changed.extend(own.changed);
                record.seeds.extend(own.seeds);
                record.evaluated.extend(own.evaluated);
                record.retime.extend(own.retime);
                all_diags.extend(ca.diags.iter().cloned());
                corner_results.push(ca);
            }
        } else {
            for (idx, (cl, tlib)) in corners.iter().zip(timing_libs).enumerate() {
                let cid = CornerId(idx as u32);
                let ca = analyze_one_corner(
                    cid,
                    cl.name,
                    cl.libs,
                    tlib,
                    &netview,
                    &graph,
                    &constant,
                    &constraints,
                    options,
                    ctx,
                    propagation,
                    keep_lowered,
                    starts[idx].take(),
                    &mut record,
                )
                .map_err(|d| vec![d])?;
                all_diags.extend(ca.diags.iter().cloned());
                corner_results.push(ca);
            }
        }

        record.constant = constant;
        Ok((
            assemble_analysis(netview, graph, constraints, corner_results, all_diags),
            record,
        ))
    }

    /// Parses and compiles `sdc_text` (named `sdc_name`) against `netlist` and `corners`, then
    /// runs [`Self::analyze`].
    pub fn analyze_sdc(
        netlist: &'a FrozenNetlist<'a>,
        corners: &[CornerLibs<'_>],
        sdc_text: &str,
        sdc_name: &str,
        options: &AnalysisOptions,
        ctx: Ctx<'_>,
    ) -> Result<Self, Vec<Diag>> {
        let compiled = CompiledConstraints::from_sdc_str(sdc_text, sdc_name, netlist, corners)
            .map_err(|e| e.diags)?;
        Self::analyze(netlist, corners, compiled, options, ctx)
    }

    /// Convenience constructor for single-corner (`"default"`) analysis from `libs` and `sdc_text`.
    pub fn analyze_single_corner(
        netlist: &'a FrozenNetlist<'a>,
        libs: &[Library],
        sdc_text: &str,
        options: &AnalysisOptions,
    ) -> Result<Self, Vec<Diag>> {
        let corners = [CornerLibs::default_corner(libs)];
        Self::analyze_sdc(netlist, &corners, sdc_text, "<sdc>", options, Ctx::NONE)
    }

    /// Returns the first (or `"default"`) corner analysis.
    #[inline]
    #[must_use]
    pub fn default_corner(&self) -> &CornerAnalysis {
        &self.corners[0]
    }

    /// Looks up a [`CornerAnalysis`] by corner name.
    #[must_use]
    pub fn corner(&self, name: &str) -> Option<&CornerAnalysis> {
        self.corners.iter().find(|c| c.corner_name == name)
    }

    /// Finds a [`NodeId`] by its canonical port or `<inst>/<pin>` name.
    #[must_use]
    pub fn find_node(&self, name: &str) -> Option<NodeId> {
        for i in 0..self.netview.num_nodes() {
            let nid = NodeId(i as u32);
            if self.netview.node_name_str(nid) == name {
                return Some(nid);
            }
        }
        // Fallback: strip `[0]` on 1-bit ports or match `<port>[0]`.
        if let Some(base) = name.strip_suffix("[0]") {
            for i in 0..self.netview.num_port_bits() {
                let nid = NodeId(i as u32);
                if self.netview.node_name_str(nid) == base {
                    return Some(nid);
                }
            }
        }
        None
    }

    /// Finds a canonical [`NetRow`] by net name (resolving any `ASSIGNS` alias to its canonical
    /// representative).
    #[must_use]
    pub fn find_net(&self, name: &str) -> Option<NetRow> {
        for i in 0..self.netview.num_nets() {
            let raw = NetRow(i as u32);
            if self.netview.net_name(raw).to_string() == name {
                return match self.netview.resolve_net(raw) {
                    NetTarget::Net(canon) => Some(canon),
                    NetTarget::Const(_) => Some(raw),
                };
            }
        }
        None
    }

    /// Returns the worst setup/recovery slack (in `ns`) across all corners for endpoint `name`.
    #[must_use]
    pub fn setup_slack_for(&self, name: &str) -> Option<f64> {
        let node = self.find_node(name)?;
        self.corners
            .iter()
            .filter_map(|c| c.setup_slack(node))
            .reduce(f64::min)
    }

    /// Returns the worst hold/removal slack (in `ns`) across all corners for endpoint `name`.
    #[must_use]
    pub fn hold_slack_for(&self, name: &str) -> Option<f64> {
        let node = self.find_node(name)?;
        self.corners
            .iter()
            .filter_map(|c| c.hold_slack(node))
            .reduce(f64::min)
    }
}

/// Warnings for constraint options that the analysis accepts but does not model, so that none is
/// dropped silently (STA-REQ-0022): `-level_sensitive` input and output delays (`T0041`),
/// `set_load -subtract_pin_load` (`T0042`) and minimum/maximum operating conditions (`T0043`).
fn unmodelled_constraint_diags(
    netview: &NetlistView<'_>,
    constraints: &CompiledConstraints,
) -> Vec<Diag> {
    let mut diags = Vec::new();
    for (cmd, delays) in [
        ("set_input_delay", &constraints.input_delays),
        ("set_output_delay", &constraints.output_delays),
    ] {
        for d in delays.iter().filter(|d| d.level_sensitive) {
            diags.push(Diag::warning(
                "T0041",
                format!(
                    "{cmd} -level_sensitive on '{}' is timed as an edge-triggered delay; \
                     level-sensitive launch and capture are not analysed (STA-REQ-0022)",
                    netview.node_name_str(d.node)
                ),
            ));
        }
    }
    let port_loads = constraints
        .port_loads
        .values()
        .filter(|l| l.subtract_pin_load)
        .map(|l| netview.node_name_str(l.port).into_owned());
    let net_loads = constraints
        .net_loads
        .values()
        .filter(|l| l.subtract_pin_load)
        .map(|l| netview.net_name_str(l.net).into_owned());
    for name in port_loads.chain(net_loads) {
        diags.push(Diag::warning(
            "T0042",
            format!(
                "set_load -subtract_pin_load on '{name}' is applied as a plain load: the pin \
                 loads of the net are not subtracted (STA-REQ-0022)"
            ),
        ));
    }
    for oc in &constraints.operating_conditions {
        let min_max = oc.min.is_some()
            || oc.max.is_some()
            || oc.min_library.is_some()
            || oc.max_library.is_some()
            || matches!(
                oc.analysis_type,
                Some(AnalysisType::BcWc | AnalysisType::OnChipVariation)
            );
        if min_max {
            diags.push(Diag::warning(
                "T0043",
                "set_operating_conditions with minimum and maximum conditions or libraries is \
                 not applied: each corner is analysed with its own libraries (STA-REQ-0022)",
            ));
        }
    }
    diags
}

#[allow(clippy::type_complexity)]
/// The wall time of one analysis phase, reported to the observer of `ctx` as `PhaseStarted` and
/// `PhaseFinished` events (JOB-REQ-0003); without an observer it costs one clock read.
struct PhaseClock<'c> {
    ctx: Ctx<'c>,
    phase: &'static str,
    t0: Instant,
}

impl<'c> PhaseClock<'c> {
    fn start(ctx: Ctx<'c>, phase: &'static str) -> Self {
        ctx.emit(|| Event::PhaseStarted { phase });
        Self {
            ctx,
            phase,
            t0: Instant::now(),
        }
    }

    fn finish(self) {
        let seconds = self.t0.elapsed().as_secs_f64();
        let phase = self.phase;
        self.ctx.emit(|| Event::PhaseFinished { phase, seconds });
    }
}

fn build_shared_and_libs<'a>(
    netlist: &'a FrozenNetlist<'a>,
    corners: &[CornerLibs<'_>],
    timing_libs: Option<Vec<TimingLib>>,
    constraints: &CompiledConstraints,
    ctx: Ctx<'_>,
) -> Result<
    (
        NetlistView<'a>,
        TimingGraph,
        Vec<TimingLib>,
        Vec<bool>,
        Vec<Diag>,
    ),
    Vec<Diag>,
> {
    let clock = PhaseClock::start(ctx, "compile_libraries");
    let timing_libs = match timing_libs {
        Some(libs) if libs.len() == corners.len() => libs,
        Some(_) => {
            return Err(vec![Diag::error(
                "T0005",
                "one compiled library view per corner is required",
            )]);
        }
        None => compile_corner_libs(corners).map_err(|d| vec![d])?,
    };
    clock.finish();

    let clock = PhaseClock::start(ctx, "netlist_view");
    let corner_lib_slices: Vec<&[Library]> = corners.iter().map(|c| c.libs).collect();
    let netview = NetlistView::with_corners(netlist, &corner_lib_slices)
        .map_err(|e| vec![Diag::error(e.code(), e.to_string())])?;
    clock.finish();

    let clock = PhaseClock::start(ctx, "timing_graph");
    let mut graph = TimingGraph::build(&netview, corners[0].libs)
        .map_err(|e| vec![Diag::error(e.code(), e.to_string())])?;
    clock.finish();
    // `set_disable_timing`, netlist constants and case analysis (`STA-REQ-0150` to
    // `STA-REQ-0157`): the same preparation as every incremental update.
    let clock = PhaseClock::start(ctx, "constants");
    let consts =
        ConstantPropagation::apply(&netview, corners[0].libs, Some(constraints), &mut graph);
    let constant = consts.constant_nodes();
    clock.finish();

    let mut diags = constraints.diags.clone();
    diags.extend(consts.diagnostics(&netview));
    diags.extend(unmodelled_constraint_diags(&netview, constraints));
    for gd in graph.diagnostics() {
        diags.push(Diag::warning(gd.code, gd.message.clone()));
    }
    for d in &constraints.input_delays {
        let has_max = d.delay_ns[An::Late.index()].iter().any(Option::is_some);
        let has_min = d.delay_ns[An::Early.index()].iter().any(Option::is_some);
        if has_max != has_min {
            let bound = if has_max { "-max" } else { "-min" };
            diags.push(Diag::note(
                "T0031",
                format!(
                    "one-sided set_input_delay ({bound} only) on '{}' (STA-REQ-0219)",
                    netview.node_name_str(d.node)
                ),
            ));
        }
    }
    for d in &constraints.output_delays {
        let has_max = d.delay_ns[An::Late.index()].iter().any(Option::is_some);
        let has_min = d.delay_ns[An::Early.index()].iter().any(Option::is_some);
        if has_max != has_min {
            let bound = if has_max { "-max" } else { "-min" };
            diags.push(Diag::note(
                "T0031",
                format!(
                    "one-sided set_output_delay ({bound} only) on '{}' (STA-REQ-0219)",
                    netview.node_name_str(d.node)
                ),
            ));
        }
    }

    Ok((netview, graph, timing_libs, constant, diags))
}

fn count_applied_exceptions(constraints: &CompiledConstraints) -> ScopeExceptions {
    let mut exc = ScopeExceptions {
        clock_groups: constraints.clock_groups.len() as u32,
        ..ScopeExceptions::default()
    };
    for e in &constraints.exceptions {
        match e.kind {
            ExceptionKind::FalsePath { .. } => exc.false_path += 1,
            ExceptionKind::MulticyclePath { .. } => exc.multicycle_path += 1,
            ExceptionKind::MaxDelay { .. } => exc.max_delay += 1,
            ExceptionKind::MinDelay { .. } => exc.min_delay += 1,
        }
    }
    exc
}

fn assemble_analysis<'a>(
    netview: NetlistView<'a>,
    graph: TimingGraph,
    constraints: CompiledConstraints,
    corners: Vec<CornerAnalysis>,
    diags: Vec<Diag>,
) -> EngineAnalysis<'a> {
    let AnalysisSummary {
        scope,
        completeness,
        sta_summary,
        sta_status,
    } = AnalysisSummary::of(&constraints, &corners);
    EngineAnalysis {
        netview,
        graph,
        constraints,
        corners,
        scope,
        completeness,
        sta_summary,
        sta_status,
        diags,
    }
}

pub(crate) struct AnalysisSummary {
    pub scope: AnalysisScope,
    pub completeness: ScopeCompleteness,
    pub sta_summary: StaSummary,
    pub sta_status: StaStatusValue,
}

impl AnalysisSummary {
    pub(crate) fn of(constraints: &CompiledConstraints, corners: &[CornerAnalysis]) -> Self {
        let first = &corners[0];
        let wire_scope = first.wire_model.scope();
        let corner_names: Vec<String> = corners.iter().map(|c| c.corner_name.clone()).collect();

        let max_unanalyzed = corners
            .iter()
            .map(|c| c.unanalyzed_arcs as u32)
            .max()
            .unwrap_or(0);
        let merged_unconstrained = corners
            .iter()
            .fold(UnconstrainedCounts::default(), |acc, c| {
                acc.max_with(c.endpoints.unconstrained)
            });
        let completeness = ScopeCompleteness {
            unanalyzed_arcs: max_unanalyzed,
            unconstrained_endpoints: merged_unconstrained,
        };

        let scope = AnalysisScope {
            corners: corner_names,
            wire_model: wire_scope.wire_model.to_string(),
            clock_model: first.clock_model.scope_name().to_string(),
            cppr: "none".to_string(),
            pocv: "none".to_string(),
            crosstalk: "none".to_string(),
            exceptions_applied: count_applied_exceptions(constraints),
            completeness,
        };

        let corner_summaries: Vec<CornerSummary> = corners
            .iter()
            .map(|c| c.endpoints.summary.clone())
            .collect();
        let sta_summary = StaSummary::from_corners(&corner_summaries);
        let sta_status = StaStatusValue::compute(&sta_summary, &completeness);
        Self {
            scope,
            completeness,
            sta_summary,
            sta_status,
        }
    }
}
