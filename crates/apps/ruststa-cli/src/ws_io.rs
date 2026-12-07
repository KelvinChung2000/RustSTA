// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Workspace revision loading, `EngineAnalysis` execution, and `rusteda.v1` envelope header
//! (`scope`, `completeness`, `metrics`) builders.

mod backend;
mod headers;
pub use backend::{parse_backend, parse_backend_choice};
pub use headers::{add_limit_headers, envelope_headers_from_store};

use rusteda_core::diag as core_diag;
use rusteda_core::job::{Ctx, Diag as JobDiag, Observer};
use rusteda_core::liberty::Library;
use rusteda_core::netlist::FrozenNetlist;
use rusteda_formats::liberty;
use rusteda_formats::sdc::{self, ConstrSection, Sdc};
use rusteda_workspace::rbin::Rbin;
use rusteda_workspace::schema::JsonMap;
use rusteda_workspace::{
    Corruption, DiagCode, Diagnostic, Error, JsonObject, Revision, Severity, Workspace, rlib,
};

use ruststa::engine::analysis::{
    AnalysisOptions, EngineAnalysis, KeepLowered, Propagation, WireModelOption,
};
use ruststa::engine::input::constr::{CompiledConstraints, CornerLibs};
use ruststa::engine::limits::MAX_LIMIT_ROWS_CEILING;
use ruststa::engine::limits::table::LimitsData;
use ruststa::engine::prop::backward::BackwardPass;
use ruststa::engine::prop::lower::Precision;
use ruststa::engine::prop::tags::DEFAULT_TAG_BUDGET;
use ruststa::engine::store::{
    PathPointKind, QueriedPath, StaStore, StaStoreData, StaStoreError, StoreMode, StorePrecision,
    canon_f64,
};
use ruststa::engine::types::NodeId;

use crate::args::{PrecisionArg, StoreArg, WireModelArg};
use crate::memory::ReleaseAtPhaseEnds;
use crate::phases::PhaseLog;
use crate::run_inputs::{RunInputs, ccs_sources, read_spef};
use ruststa::engine::store::from_analysis::{
    StoreInput, build_store_from_analysis_with_ctx, build_store_from_required, check_store_tables,
};

/// Options for running STA on a workspace revision.
#[derive(Debug, Clone)]
pub struct StaRunOptions {
    pub corners: Vec<String>,
    pub backend_arg: String,
    pub precision: PrecisionArg,
    pub max_paths: usize,
    pub store_mode: StoreArg,
    /// Limit of the propagation state of one corner in GiB (`STA-REQ-0024`).
    pub max_state_gib: f64,
    /// Rows kept per corner and kind by the limit checks (`STA-REQ-0810`).
    pub max_limit_rows: usize,
    /// The wire model every analyzed corner must use (`--require-wire-model`, `STA-REQ-0821`).
    pub require_wire_model: Option<WireModelArg>,
    /// The rules of the pulse checks (`--pulse-groups`, `--pulse-pins`; `STA-REQ-0816`,
    /// `STA-REQ-0817`).
    pub pulse_rules: ruststa::engine::limits::PulseRules,
    /// How the design-rule limits of a clock map to pins (`--clock-limits`, `STA-REQ-0808`).
    pub clock_limits: ruststa::engine::limits::ClockLimitScope,
    /// Run the corners at once with one worker thread per corner (`--concurrent-corners`,
    /// `STA-REQ-0024`).
    pub concurrent_corners: bool,
    pub inputs: RunInputs,
}

/// Code of an analysis whose wire model is not the required one (`STA-REQ-0821`).
pub const CODE_WIRE_MODEL: DiagCode = DiagCode::of("T0135");

/// Rejects a revision without extracted parasitics before it is analyzed, when `require` asks
/// for them (`STA-REQ-0821`).
pub fn check_wire_model_inputs(
    rev: &Revision,
    require: Option<WireModelArg>,
    diags: &mut Vec<Diagnostic>,
) -> Result<(), Error> {
    if require == Some(WireModelArg::SpefRc) && !rev.has_table("parasitics") {
        let msg = "--require-wire-model spef_rc: the revision has no extracted parasitics \
                   (import --spef FILE --spef-corner NAME with its netlist)";
        diags.push(Diagnostic::new(Severity::Error, CODE_WIRE_MODEL, msg));
        return Err(Error::input_rejected(msg));
    }
    Ok(())
}

/// Rejects an analysis whose corners do not all use the required wire model (`STA-REQ-0821`).
pub fn check_wire_model(
    analysis: &EngineAnalysis<'_>,
    require: Option<WireModelArg>,
    diags: &mut Vec<Diagnostic>,
) -> Result<(), Error> {
    let Some(want) = require else {
        return Ok(());
    };
    for c in &analysis.corners {
        let got = c.wire_model.scope().wire_model;
        if got != want.as_str() {
            let msg = format!(
                "--require-wire-model {}: corner {} is analyzed with wire model {got}",
                want.as_str(),
                c.corner_name
            );
            diags.push(Diagnostic::new(
                Severity::Error,
                CODE_WIRE_MODEL,
                msg.clone(),
            ));
            return Err(Error::input_rejected(msg));
        }
    }
    Ok(())
}

/// Validates `--max-limit-rows` (`STA-REQ-0810`).
pub fn validate_limit_rows(rows: usize) -> Result<(), Error> {
    if rows > MAX_LIMIT_ROWS_CEILING {
        return Err(Error::usage(format!(
            "--max-limit-rows must be at most {MAX_LIMIT_ROWS_CEILING}"
        )));
    }
    Ok(())
}

/// The tables and envelope headers of an analysis (`STA-REQ-0302`, `STA-REQ-0806`).
#[derive(Debug)]
pub struct AnalysisTables {
    /// The timing table.
    pub store: StaStoreData,
    /// The pin limit table.
    pub limits: LimitsData,
    /// Envelope `scope`.
    pub scope: JsonObject,
    /// Envelope `completeness`.
    pub completeness: JsonObject,
    /// Envelope `metrics`.
    pub metrics: JsonObject,
}

/// SI rows grouped by timing corner in evaluation order.
#[derive(Debug, serde::Serialize)]
pub struct CornerCrosstalk {
    pub corner: String,
    pub victims: Vec<ruststa::engine::delay::crosstalk::CrosstalkReport>,
}

/// The timing table of an analysis and its envelope headers, without its pin limit table, which
/// [`run_sta_on_revision_with`] and [`tables_of_analysis_with`] hand over before the timing table
/// is built.
#[derive(Debug)]
pub struct TimingTables {
    /// The timing table.
    pub store: StaStoreData,
    pub crosstalk: Vec<CornerCrosstalk>,
    /// Envelope `scope`.
    pub scope: JsonObject,
    /// Envelope `completeness`.
    pub completeness: JsonObject,
    /// Envelope `metrics`.
    pub metrics: JsonObject,
}

impl TimingTables {
    /// These tables with the pin limit table `limits`.
    fn with_limits(self, limits: LimitsData) -> AnalysisTables {
        AnalysisTables {
            store: self.store,
            limits,
            scope: self.scope,
            completeness: self.completeness,
            metrics: self.metrics,
        }
    }
}

/// The pin limit table of an analysis, kept by a caller that wants the tables together.
fn keep_limits(slot: &mut Option<LimitsData>) -> impl FnMut(LimitsData) -> Result<(), Error> + '_ {
    |limits| {
        *slot = Some(limits);
        Ok(())
    }
}

/// Converts a `rusteda_core::job::Diag` into a workspace envelope [`Diagnostic`].
pub fn convert_job_diag(d: &JobDiag) -> Diagnostic {
    let sev = match d.severity {
        core_diag::Severity::Note => Severity::Note,
        core_diag::Severity::Warning => Severity::Warning,
        core_diag::Severity::Error => Severity::Error,
    };
    let code = DiagCode::parse(&d.code).unwrap_or(DiagCode::of("T0001"));
    let loc = d.location.as_ref().map(|l| {
        let file = if l.file.is_empty() {
            "<design>".to_string()
        } else {
            l.file.clone()
        };
        (file, l.line.max(1), l.column.max(1))
    });
    Diagnostic::from_parts(sev, code, loc, d.message.clone(), d.help.clone())
}

/// Maps a [`StaStoreError`] into a workspace [`Error`].
pub fn map_store_error(err: StaStoreError) -> Error {
    match err {
        StaStoreError::Workspace(w) => w,
        StaStoreError::CorruptTable { path, reason } => {
            Error::corrupt(&path, Corruption::Json { reason })
        }
        StaStoreError::SummaryModeUnavailable { operation } => Error::input_rejected(format!(
            "cannot {operation}: sta.rbin was written in summary mode (--sta-store summary); re-run with --sta-store full"
        )),
        StaStoreError::UnknownPin { name } => Error::UnknownHandle {
            handle: name,
            reason: "no such pin in timing table".to_string(),
        },
        StaStoreError::UnknownPort { name } => Error::UnknownHandle {
            handle: name,
            reason: "no such port in timing table".to_string(),
        },
        StaStoreError::UnknownInstance { name } => Error::UnknownHandle {
            handle: name,
            reason: "no such instance in timing table".to_string(),
        },
        StaStoreError::NotAnEndpoint { name } => {
            Error::input_rejected(format!("'{name}' is not a timing endpoint"))
        }
        StaStoreError::PathRankOutOfRange { rank, total } => Error::UnknownHandle {
            handle: format!("path{}", rank + 1),
            reason: format!("out of range (revision has {total} ranked paths)"),
        },
        StaStoreError::CornerOutOfRange { corner, total } => Error::input_rejected(format!(
            "corner index {corner} out of range (total {total})"
        )),
    }
}

/// Decodes the [`Sdc`] model from a revision's `"constraints"` table (`CONSTR v1` `.rbin` or
/// `constraints/merged.sdc`).
pub fn load_sdc_from_revision(rev: &Revision) -> Result<(Sdc, String), Error> {
    let table_path = rev.table_path("constraints")?;
    if std::fs::symlink_metadata(&table_path).is_ok_and(|m| m.is_dir()) {
        let bytes = rev.read_table_file("constraints", "merged.sdc")?;
        let text = String::from_utf8(bytes).map_err(|e| {
            Error::corrupt(
                &table_path,
                Corruption::Json {
                    reason: format!("invalid UTF-8 in merged.sdc: {e}"),
                },
            )
        })?;
        let source = sdc::Source::new(table_path.to_string_lossy(), &text);
        let sdc_model = ruststa::engine::input::constr::read_sdc(
            &source,
            &sdc::Env::default(),
            &sdc::Limits::default(),
        );
        return Ok((sdc_model, text));
    }

    let rbin = rev.open_rbin("constraints", "CONSTR", 1..=1)?;
    rbin.verify_hash()?;
    let mut sections = Vec::with_capacity(rbin.sections().len());
    for s in rbin.sections() {
        let bytes = rbin.section_bytes(s.id)?.to_vec();
        sections.push(ConstrSection {
            id: s.id as u16,
            elem_size: s.elem_size,
            count: s.count(),
            bytes,
        });
    }
    let sdc_model = Sdc::from_sections(&sections).map_err(|e| {
        Error::corrupt(
            rbin.path(),
            Corruption::Json {
                reason: format!("invalid CONSTR v1 sections: {e}"),
            },
        )
    })?;
    let mut canon_text = sdc::write(&sdc_model);
    if sdc_model.units.time_to_ns.is_some() || sdc_model.units.cap_to_pf.is_some() {
        let mut prefix = String::from("set_units");
        if sdc_model.units.time_to_ns.is_some() {
            prefix.push_str(" -time 1ns");
        }
        if sdc_model.units.cap_to_pf.is_some() {
            prefix.push_str(" -capacitance 1pF");
        }
        prefix.push('\n');
        canon_text.insert_str(0, &prefix);
    }
    Ok((sdc_model, canon_text))
}

/// Loads the libraries of `rev` grouped by corner in revision order (or filtered by
/// `requested_corners`).
pub fn load_corner_libraries(
    ws: &Workspace,
    rev: &Revision,
    requested_corners: &[String],
    diags: &mut Vec<Diagnostic>,
) -> Result<Vec<(String, Vec<Library>)>, Error> {
    if rev.meta().libraries.is_empty() {
        return Err(Error::MissingTable {
            rev: rev.rev(),
            table: "libraries".to_string(),
        });
    }

    let available_corners: Vec<String> = {
        let mut v = Vec::new();
        for entry in &rev.meta().libraries {
            if !v.contains(&entry.corner) {
                v.push(entry.corner.clone());
            }
        }
        v
    };

    let target_corners: Vec<String> = if requested_corners.is_empty() {
        available_corners.clone()
    } else {
        let mut v = Vec::new();
        for c in requested_corners {
            if !available_corners.contains(c) {
                let msg = format!(
                    "corner '{c}' has no libraries in revision {} (available: {})",
                    rev.rev(),
                    available_corners.join(", ")
                );
                diags.push(Diagnostic::new(
                    Severity::Error,
                    DiagCode::of("T0005"),
                    msg.clone(),
                ));
                return Err(Error::input_rejected(msg));
            }
            if !v.contains(c) {
                v.push(c.clone());
            }
        }
        v
    };

    let mut out = Vec::with_capacity(target_corners.len());
    for corner in target_corners {
        let entries = rlib::libraries_of_corner(rev, &corner);
        let mut libs = Vec::with_capacity(entries.len());
        for entry in entries {
            let (lib, _) = rlib::load_or_recompile(ws, rev, &entry.name, &entry.corner, |raw| {
                let text = std::str::from_utf8(raw).map_err(|e| {
                    Error::input_rejected(format!(
                        "invalid UTF-8 in cached Liberty file {}: {e}",
                        entry.name
                    ))
                })?;
                let (parsed, _) = liberty::read_text_diags(text, &entry.source)
                    .map_err(|e| Error::input_rejected(format!("{e:?}")))?;
                Ok::<_, Error>(parsed)
            })
            .map_err(|e| match e {
                rusteda_workspace::PutError::Compile(err)
                | rusteda_workspace::PutError::Workspace(err) => err,
            })?;
            libs.push(lib);
        }
        out.push((corner, libs));
    }
    Ok(out)
}

/// The analysis options, the backend name of the scope, and the precision and mode of the table
/// that `opts` ask for.
pub fn analysis_settings(
    opts: &StaRunOptions,
) -> Result<(AnalysisOptions, &'static str, StorePrecision, StoreMode), Error> {
    let (backend_kind, device_choice, backend_scope_name) =
        parse_backend_choice(&opts.backend_arg)?;
    let (precision, store_precision) = match opts.precision {
        PrecisionArg::F64 => (Precision::F64, StorePrecision::F64),
        PrecisionArg::F32 => (Precision::F32, StorePrecision::F32),
    };
    let store_mode = match opts.store_mode {
        StoreArg::Full => StoreMode::Full,
        StoreArg::Summary => StoreMode::Summary,
    };
    let analysis_opts = AnalysisOptions {
        backend: backend_kind,
        device: device_choice,
        precision,
        wire_model: WireModelOption::Auto,
        parasitics: Vec::new(),
        scenarios: opts.inputs.scenarios.clone(),
        cppr: !opts.inputs.no_cppr,
        cppr_mode: opts.inputs.cppr_mode,
        crosstalk: opts.inputs.crosstalk,
        tag_budget: DEFAULT_TAG_BUDGET,
        max_state_bytes: (opts.max_state_gib * f64::from(1u32 << 30)) as u64,
        max_limit_rows: opts.max_limit_rows,
        pulse_rules: opts.pulse_rules,
        clock_limits: opts.clock_limits,
        concurrent_corners: opts.concurrent_corners,
        ..AnalysisOptions::default()
    };
    Ok((
        analysis_opts,
        backend_scope_name,
        store_precision,
        store_mode,
    ))
}

/// Compiles the constraints of a revision, reporting their diagnostics as `ruststa run` does.
pub fn compile_constraints(
    sdc_model: &Sdc,
    frozen: &FrozenNetlist<'_>,
    corner_refs: &[CornerLibs<'_>],
    diags: &mut Vec<Diagnostic>,
) -> Result<CompiledConstraints, Error> {
    match CompiledConstraints::compile(sdc_model, frozen, corner_refs) {
        Ok(c) => Ok(c),
        Err(err) => {
            for d in &err.diags {
                diags.push(convert_job_diag(d));
            }
            let first_msg = err
                .diags
                .iter()
                .find(|d| d.severity == core_diag::Severity::Error)
                .map_or_else(
                    || "constraint compilation failed".to_string(),
                    |d| d.message.clone(),
                );
            Err(Error::input_rejected(first_msg))
        }
    }
}

/// The error of a failed analysis, its diagnostics added to `diags` (`STA-REQ-0304`).
pub fn analysis_error(err_diags: &[JobDiag], diags: &mut Vec<Diagnostic>) -> Error {
    if let Some(d) = err_diags
        .iter()
        .find(|d| d.code == "A0501" || d.code == "T0002")
    {
        diags.push(Diagnostic::new(
            Severity::Error,
            DiagCode::of("A0501"),
            d.message.clone(),
        ));
        return Error::BackendUnavailable(d.message.clone());
    }
    for d in err_diags {
        diags.push(convert_job_diag(d));
    }
    let first_msg = err_diags.first().map_or_else(
        || "timing analysis failed".to_string(),
        |d| d.message.clone(),
    );
    Error::input_rejected(first_msg)
}

/// The timing and limit tables of `analysis` and their envelope headers, the analysis
/// diagnostics added to `diags` (`STA-REQ-0302`, `STA-REQ-0806`). `required` holds the required
/// times of every corner when the analysis computed them for its table
/// (`KeepLowered::ForTable`); without them each corner is lowered again for its backward pass.
/// The limit table is built first and takes the kept limit rows of the corners
/// (`LimitsData::from_analysis_releasing`), so that the timing table is built without them.
#[allow(clippy::too_many_arguments)]
pub fn table_of_analysis(
    analysis: &mut EngineAnalysis<'_>,
    required: Option<Vec<BackwardPass>>,
    corner_libs_owned: &[(String, Vec<Library>)],
    backend_scope_name: &str,
    store_precision: StorePrecision,
    store_mode: StoreMode,
    max_paths: usize,
    max_limit_rows: usize,
    diags: &mut Vec<Diagnostic>,
) -> Result<AnalysisTables, Error> {
    let mut limits = None;
    let timing = tables_of_analysis_with(
        analysis,
        required,
        corner_libs_owned,
        backend_scope_name,
        store_precision,
        store_mode,
        max_paths,
        max_limit_rows,
        diags,
        &mut keep_limits(&mut limits),
    )?;
    Ok(timing.with_limits(limits.expect("the limit table is built before the timing table")))
}

/// [`table_of_analysis`] that hands the limit table to `limits_out` as soon as it is built, and
/// before the timing table is built, so that a caller that stages it at once never holds both
/// tables (AGENTS rule 9). An error of `limits_out` is returned before the timing table is built.
#[allow(clippy::too_many_arguments)]
pub fn tables_of_analysis_with(
    analysis: &mut EngineAnalysis<'_>,
    required: Option<Vec<BackwardPass>>,
    corner_libs_owned: &[(String, Vec<Library>)],
    backend_scope_name: &str,
    store_precision: StorePrecision,
    store_mode: StoreMode,
    max_paths: usize,
    max_limit_rows: usize,
    diags: &mut Vec<Diagnostic>,
    limits_out: &mut dyn FnMut(LimitsData) -> Result<(), Error>,
) -> Result<TimingTables, Error> {
    for d in &analysis.diags {
        diags.push(convert_job_diag(d));
    }
    let n_endpoints = analysis
        .corners
        .iter()
        .map(|c| c.endpoints.endpoints.len())
        .max()
        .unwrap_or(0);
    ruststa::engine::store::layout::check_store_capacity(n_endpoints, analysis.corners.len())
        .map_err(Error::input_rejected)?;
    check_store_tables(&StoreInput::of(analysis), backend_scope_name)
        .map_err(Error::input_rejected)?;
    let top_k = max_paths.max(100);
    let log = PhaseLog::get();
    let limits = PhaseLog::time(log, "limits_build", || {
        LimitsData::from_analysis_releasing(analysis, max_limit_rows)
    });
    limits_out(limits)?;
    let analysis = &*analysis;
    let store_data = PhaseLog::time(log, "store_build", || {
        let ctx = Ctx::new(None, log.map(|l| l as &dyn Observer));
        match required {
            // Each corner's required times are dropped once its rows are built.
            Some(required) => build_store_from_required(
                analysis,
                required,
                corner_libs_owned,
                backend_scope_name,
                store_precision,
                store_mode,
                top_k,
                ctx,
            ),
            None => build_store_from_analysis_with_ctx(
                analysis,
                None,
                corner_libs_owned,
                backend_scope_name,
                store_precision,
                store_mode,
                top_k,
                ctx,
            ),
        }
    });
    // The headers are read from the in-memory table: no bytes are encoded here; `ruststa run`
    // encodes the table once, when it stages `sta.rbin`.
    let (store_data, scope_obj, comp_obj, metrics_obj) =
        PhaseLog::time(log, "store_headers", || {
            let opened = StaStore::from_data(store_data).map_err(map_store_error)?;
            let (scope_obj, comp_obj, metrics_obj) = envelope_headers_from_store(&opened, None)?;
            let data = opened
                .into_data()
                .ok_or_else(|| Error::internal("an in-memory timing table lost its data"))?;
            Ok::<_, Error>((data, scope_obj, comp_obj, metrics_obj))
        })?;
    Ok(TimingTables {
        store: store_data,
        crosstalk: analysis
            .corners
            .iter()
            .filter(|ca| !ca.crosstalk.is_empty())
            .map(|ca| CornerCrosstalk {
                corner: ca.corner_name.clone(),
                victims: ca.crosstalk.clone(),
            })
            .collect(),
        scope: scope_obj,
        completeness: comp_obj,
        metrics: metrics_obj,
    })
}

/// Runs multi-corner static timing analysis on `rev` and returns its tables and envelope
/// headers.
pub fn run_sta_on_revision(
    ws: &Workspace,
    rev: &Revision,
    opts: &StaRunOptions,
    diags: &mut Vec<Diagnostic>,
) -> Result<AnalysisTables, Error> {
    let mut limits = None;
    let timing = run_sta_on_revision_with(ws, rev, opts, diags, &mut keep_limits(&mut limits))?;
    Ok(timing.with_limits(limits.expect("the limit table is built before the timing table")))
}

/// [`run_sta_on_revision`] that hands the pin limit table to `limits_out` before the timing
/// table is built ([`tables_of_analysis_with`]).
pub fn run_sta_on_revision_with(
    ws: &Workspace,
    rev: &Revision,
    opts: &StaRunOptions,
    diags: &mut Vec<Diagnostic>,
    limits_out: &mut dyn FnMut(LimitsData) -> Result<(), Error>,
) -> Result<TimingTables, Error> {
    let (mut analysis_opts, backend_scope_name, store_precision, store_mode) =
        analysis_settings(opts)?;
    if opts.inputs.spef.is_empty() {
        check_wire_model_inputs(rev, opts.require_wire_model, diags)?;
    }
    let log = PhaseLog::get();
    let netlist_rbin: Rbin = PhaseLog::time(log, "open_netlist", || {
        rusteda_workspace::netlist::open_rev(rev)
    })?;
    let frozen: FrozenNetlist<'_> = PhaseLog::time(log, "decode_netlist", || {
        rusteda_workspace::netlist::decode(&netlist_rbin)
    })?;
    let loaded_sdc;
    let sdc_model = if let Some(sdc) = &opts.inputs.sdc {
        sdc
    } else {
        loaded_sdc = PhaseLog::time(log, "load_constraints", || load_sdc_from_revision(rev))?.0;
        &loaded_sdc
    };
    let pvt_names = opts.inputs.pvt_names(&opts.corners);
    let corner_libs_owned = PhaseLog::time(log, "load_libraries", || {
        load_corner_libraries(ws, rev, &pvt_names, diags)
    })?;

    let analyzed_pvt: Vec<_> = corner_libs_owned
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    analysis_opts.ccs_libs = opts.inputs.ccs_libs.clone();
    analysis_opts.ccs_corner_libs = ccs_sources(ws, rev, &analyzed_pvt, &opts.inputs);
    let corner_refs: Vec<CornerLibs<'_>> = corner_libs_owned
        .iter()
        .map(|(name, libs)| CornerLibs::new(name.as_str(), libs.as_slice()))
        .collect();
    let rc_names: Vec<String> = if opts.inputs.scenarios.is_empty() {
        corner_libs_owned.iter().map(|(n, _)| n.clone()).collect()
    } else {
        opts.inputs
            .scenarios
            .iter()
            .filter_map(|s| s.rc_corner.clone())
            .collect()
    };
    analysis_opts.parasitics = PhaseLog::time(log, "load_parasitics", || {
        load_run_parasitics(rev, &rc_names, &opts.inputs, &analysis_opts.resources)
    })?;

    let compiled = PhaseLog::time(log, "compile_constraints", || {
        compile_constraints(sdc_model, &frozen, &corner_refs, diags)
    })?;
    // The pages that each phase of the analysis frees go back to the system as it ends, so that
    // the arenas of the worker threads do not keep them through the phases that follow.
    let release = ReleaseAtPhaseEnds::new(log.map(|l| l as &dyn Observer));
    let ctx = Ctx::new(None, Some(&release));
    // A full table needs the backward pass of every corner: each corner computes it before the
    // next one is analyzed and releases its lowered problem, so the store does not lower the
    // corners a second time.
    let keep_lowered = store_mode == StoreMode::Full;
    let (mut analysis, record) = EngineAnalysis::analyze_with(
        &frozen,
        &corner_refs,
        None,
        compiled,
        &analysis_opts,
        ctx,
        Propagation::Full,
        if keep_lowered {
            KeepLowered::ForTable
        } else {
            KeepLowered::No
        },
    )
    .map_err(|err_diags| analysis_error(&err_diags, diags))?;
    // Every corner has bound its parasitics: the parsed extraction is not read again, so it is
    // released before the table is built.
    drop(analysis_opts);
    // Every corner has compiled its libraries into its own `TimingLib`: the table reads only how
    // many libraries each corner has, so their parsed cells and tables are released before the
    // table is built (AGENTS rule 9).
    drop(corner_refs);
    let corner_libs_owned = library_counts(corner_libs_owned);
    let corner_libs_owned = if opts.inputs.scenarios.is_empty() {
        corner_libs_owned
    } else {
        opts.inputs
            .scenarios
            .iter()
            .map(|scenario| {
                let (_, libs) = corner_libs_owned
                    .iter()
                    .find(|(name, _)| *name == scenario.pvt_corner)
                    .expect("validated PVT corner");
                (scenario.name.clone(), libs.clone())
            })
            .collect()
    };
    check_wire_model(&analysis, opts.require_wire_model, diags)?;
    // The table reads the node-ordered propagation values of each corner; the level-ordered copy
    // is not read again, so it is released before the table is built (AGENTS rule 9: on OpenC910
    // about 3 GB).
    for corner in &mut analysis.corners {
        corner.propagated.values = Default::default();
    }
    let actual_backend = analysis
        .corners
        .first()
        .map(|c| c.propagated.stats.backend.name())
        .unwrap_or(backend_scope_name);
    tables_of_analysis_with(
        &mut analysis,
        keep_lowered.then_some(record.required),
        &corner_libs_owned,
        actual_backend,
        store_precision,
        store_mode,
        opts.max_paths,
        opts.max_limit_rows,
        diags,
        limits_out,
    )
}

/// The libraries of every corner reduced to their number, the only part of them that the timing
/// table records (`CornerRec::lib_count`): each library is replaced by an empty one, which holds
/// no cell, table or template.
fn library_counts(corners: Vec<(String, Vec<Library>)>) -> Vec<(String, Vec<Library>)> {
    corners
        .into_iter()
        .map(|(corner, libs)| (corner, libs.iter().map(|_| Library::default()).collect()))
        .collect()
}

/// Computes `(logic_levels, cell_delay_ns, wire_delay_ns, cell_delay_pct, wire_delay_pct)` for a
/// [`QueriedPath`].
pub fn path_delay_breakdown(p: &QueriedPath) -> (u32, f64, f64, f64, f64) {
    let mut logic_levels = 0u32;
    let mut cell_delay_ns = 0.0f64;
    let mut wire_delay_ns = 0.0f64;
    for (index, pt) in p.points.iter().enumerate() {
        match pt.kind {
            PathPointKind::Cell => {
                logic_levels += 1;
                cell_delay_ns += pt.incr_delay;
            }
            PathPointKind::Net => {
                wire_delay_ns += pt.incr_delay;
            }
            PathPointKind::Port if index > 0 => wire_delay_ns += pt.incr_delay,
            PathPointKind::Port | PathPointKind::ClockLaunch => {}
        }
    }
    let total = cell_delay_ns + wire_delay_ns;
    let (cell_pct, wire_pct) = if total > 0.0 {
        let cp = ((cell_delay_ns / total) * 1000.0).round() / 10.0;
        let wp = ((wire_delay_ns / total) * 1000.0).round() / 10.0;
        (canon_f64(cp), canon_f64(wp))
    } else if logic_levels > 0 {
        (100.0, 0.0)
    } else {
        (0.0, 0.0)
    };
    (
        logic_levels,
        canon_f64(cell_delay_ns),
        canon_f64(wire_delay_ns),
        cell_pct,
        wire_pct,
    )
}

/// Builds `(top_paths, truncated_paths)` from `store` for `ruststa run` and `ruststa update`.
pub fn top_paths_from_store(
    store: &StaStore,
    max_paths: usize,
) -> Result<(Vec<JsonObject>, u32), Error> {
    let v = store.view().map_err(map_store_error)?;
    let n_ranked = v.path_rank.len();
    let mut setup_violating = 0usize;
    let mut setup_total = 0usize;
    for pr in v.path_rank {
        if !pr.check_kind().is_hold() {
            setup_total += 1;
            if pr.slack_ns < 0.0 {
                setup_violating += 1;
            }
        }
    }

    let pool_count = if setup_violating > 0 {
        setup_violating
    } else if setup_total > 0 {
        setup_total
    } else {
        n_ranked
    };
    let take_count = max_paths.min(pool_count).min(n_ranked);
    let mut top_paths = Vec::with_capacity(take_count);

    for rank_idx in 0..take_count {
        let p = store.query_path_handle(rank_idx).map_err(map_store_error)?;
        let handle = format!("path{}", rank_idx + 1);
        let startpoint = p
            .points
            .first()
            .map_or_else(|| p.endpoint_name.clone(), |pt| pt.name.clone());
        let (logic_levels, _, _, cell_pct, wire_pct) = path_delay_breakdown(&p);
        let mut obj = JsonObject::new();
        obj.insert("handle", &handle)?;
        obj.insert("slack_ns", &canon_f64(p.slack))?;
        obj.insert("startpoint", &startpoint)?;
        obj.insert("endpoint", &p.endpoint_name)?;
        obj.insert("logic_levels", &logic_levels)?;
        obj.insert("cell_delay_pct", &cell_pct)?;
        obj.insert("wire_delay_pct", &wire_pct)?;
        obj.insert("kind", &p.check_kind)?;
        top_paths.push(obj);
    }

    let truncated = pool_count.saturating_sub(top_paths.len()) as u32;
    Ok((top_paths, truncated))
}

/// Converts a `JsonObject` into a `serde_json::Map<String, serde_json::Value>` (`JsonMap`) for
/// `Txn::set_history_metrics`.
pub fn json_object_to_map(obj: &JsonObject) -> JsonMap {
    serde_json::from_str(obj.to_raw().as_str()).unwrap_or_default()
}

/// Computes `metric_deltas` between `old_metrics` and `new_metrics`.
pub fn compute_metric_deltas(
    old_map: Option<&JsonMap>,
    new_map: &JsonMap,
) -> Result<JsonObject, Error> {
    let mut deltas = JsonObject::new();
    let Some(old) = old_map else {
        return Ok(deltas);
    };
    for key in [
        "wns_ns",
        "tns_ns",
        "violating_endpoints",
        "whs_ns",
        "ths_ns",
        "hold_violating_endpoints",
        "worst_setup_slack_ns",
        "worst_hold_slack_ns",
    ] {
        if let (Some(ov), Some(nv)) = (old.get(key), new_map.get(key)) {
            if let (Some(oi), Some(ni)) = (ov.as_i64(), nv.as_i64()) {
                deltas.insert(key, &(ni - oi))?;
            } else if let (Some(of), Some(nf)) = (ov.as_f64(), nv.as_f64()) {
                deltas.insert(key, &canon_f64(nf - of))?;
            }
        }
    }
    Ok(deltas)
}

/// Checks if a handle string has an underscore (`inst_841`, `path_1`, etc.) and returns a
/// suggestion without the underscore (`CONTRACT.md` §2).
pub fn strip_underscore_handle_suggestion(raw: &str) -> Option<String> {
    for prefix in ["inst", "net", "pin", "port", "path", "mm", "sel"] {
        if let Some(rest) = raw.strip_prefix(prefix)
            && let Some(digits) = rest.strip_prefix('_')
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("{prefix}{digits}"));
        }
    }
    None
}

/// Resolves a corner index in `store` from an optional corner name (`None` selects the worst
/// setup corner).
pub fn resolve_store_corner(
    store: &StaStore,
    corner: Option<&str>,
    diags: &mut Vec<Diagnostic>,
) -> Result<(usize, String), Error> {
    let v = store.view().map_err(map_store_error)?;
    if let Some(want) = corner {
        for (idx, cr) in v.corners.iter().enumerate() {
            let name = v.strings.get(cr.name_str).unwrap_or("");
            if name == want {
                return Ok((idx, name.to_string()));
            }
        }
        let msg = format!("corner '{want}' not found in timing table");
        diags.push(Diagnostic::new(
            Severity::Error,
            DiagCode::of("T0005"),
            msg.clone(),
        ));
        return Err(Error::input_rejected(msg));
    }

    let summary_rep = store.query_summary().map_err(map_store_error)?;
    let mut best_idx = 0usize;
    let mut best_wns = f64::INFINITY;
    for row in &summary_rep.rows {
        if row.path_group == "**" && row.setup_wns < best_wns {
            best_wns = row.setup_wns;
            best_idx = row.corner_idx;
        }
    }
    let name = v
        .corners
        .get(best_idx)
        .and_then(|c| v.strings.get(c.name_str).ok())
        .unwrap_or("default")
        .to_string();
    Ok((best_idx, name))
}

/// Returns the canonical 1-based handle (`port<N>` or `pin<N>`) for a graph `NodeId`.
pub fn node_handle_string(node: NodeId, num_port_bits: u32) -> String {
    if node.0 < num_port_bits {
        format!("port{}", node.0 + 1)
    } else {
        format!("pin{}", (node.0 - num_port_bits) + 1)
    }
}

/// Resolves the hierarchical pin or port name of `node` from `StaStoreView`.
pub fn resolve_node_name(
    v: &ruststa::engine::store::StaStoreView<'_>,
    node: NodeId,
) -> Option<String> {
    if let Some(nr) = v.node_rec.get(node.index())
        && nr.pad != ruststa::engine::store::NO_INDEX
        && let Ok(s) = v.name_hash.format_bucket(nr.pad, &v.strings)
    {
        return Some(s);
    }
    if let Some(nb) = v.name_hash.find_node_bucket(node)
        && let Ok(s) = v.name_hash.format_bucket(nb, &v.strings)
    {
        return Some(s);
    }
    None
}

fn load_run_parasitics(
    rev: &Revision,
    corners: &[String],
    inputs: &RunInputs,
    resources: &ruststa::engine::analysis::ResourceLimits,
) -> Result<Vec<std::sync::Arc<ruststa::engine::delay::spef::ParasiticInput>>, Error> {
    use ruststa::engine::delay::spef::ParasiticInput;
    use std::sync::Arc;
    let remaining: Vec<_> = corners
        .iter()
        .filter(|name| !inputs.spef.contains_key(*name))
        .cloned()
        .collect();
    let mut parasitics = if remaining.is_empty() {
        Vec::new()
    } else {
        load_parasitics_with(rev, &remaining, true, inputs.crosstalk.then_some(resources))?
    };
    let limits = rusteda_formats::spef::Limits::default();
    for (name, path) in &inputs.spef {
        if !corners.contains(name) {
            return Err(Error::usage(format!("unused RC corner '{name}'")));
        }
        let source = read_spef(path, limits)?;
        let normalized = crate::run_inputs::normalize_spef_cap_records(&source);
        let parsed = rusteda_formats::spef::read(&normalized, limits)
            .map_err(|e| Error::input_rejected(format!("{}: {e}", path.display())))?;
        let mut input = ParasiticInput::released_after_bind(name, Arc::new(parsed));
        if inputs.crosstalk {
            let caps = ruststa::engine::delay::crosstalk::extract_spef_couplings(
                source.as_bytes(),
                resources,
            )
            .map_err(|e| Error::input_rejected(format!("{}: {}", e.code, e.message)))?;
            input = input.with_couplings(caps);
        }
        parasitics.push(Arc::new(input));
    }
    Ok(parasitics)
}

/// The extracted parasitics of the corners `corners` of `rev`, from its `PARASIT` table: a
/// version 1 table binds one corner, a version 2 table one source per corner (STA-REQ-0700,
/// `STA-REQ-0820`, RCLI-REQ-0075). Only the requested corners are parsed; a requested corner
/// without a source is left out, and the analysis then rejects it (`T0070`). No table: empty.
/// The parse is a pure function of the source and its limits, so corners whose sources and
/// limits are byte-identical share one parse.
pub fn load_parasitics(
    rev: &Revision,
    corners: &[String],
) -> Result<Vec<std::sync::Arc<ruststa::engine::delay::spef::ParasiticInput>>, Error> {
    load_parasitics_with(rev, corners, false, None)
}

/// [`load_parasitics`] for one analysis, which releases each parsed extraction once it has
/// bound the corners that share it (`ParasiticInput::released_after_bind`).
pub fn load_parasitics_for_one_analysis(
    rev: &Revision,
    corners: &[String],
) -> Result<Vec<std::sync::Arc<ruststa::engine::delay::spef::ParasiticInput>>, Error> {
    load_parasitics_with(rev, corners, true, None)
}

/// Parses a large standard SPEF across Rayon threads by splitting independent
/// `*D_NET` blocks while sharing the `*SPEF`/`*NAME_MAP`/`*PORTS` header.
/// Falls back to exact serial `spef::read` on small inputs, non-standard syntax,
/// or any diagnostic/limit error so diagnostics and line numbers remain identical.
fn read_spef_parallel(
    source: &str,
    limits: rusteda_formats::spef::Limits,
) -> Result<rusteda_formats::spef::Spef, rusteda_formats::spef::Error> {
    use rayon::prelude::*;
    let serial = || rusteda_formats::spef::read(source, limits);
    let threads = rayon::current_num_threads();
    if source.len() < 1_000_000 || threads <= 1 {
        return serial();
    }
    let bytes = source.as_bytes();
    if bytes.windows(2).any(|w| w == b"/*") {
        return serial();
    }
    let mut dnet_starts: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i + 8 < bytes.len() {
        if bytes[i] == b'\n' && bytes[i + 1] == b'*' {
            let rest = &bytes[i + 2..];
            if rest.starts_with(b"D_NET") && rest.get(5).is_some_and(|b| matches!(b, b' ' | b'\t'))
            {
                dnet_starts.push(i + 1);
            } else if rest.starts_with(b"R_NET") {
                return serial();
            }
        }
        i += 1;
    }
    if dnet_starts.len() < 64 {
        return serial();
    }
    let header_end = dnet_starts[0];
    if header_end > source.len() / 2 {
        return serial();
    }
    let header = &source[..header_end];
    let num_chunks = threads.clamp(2, 12).min(dnet_starts.len() / 16);
    let nets_per_chunk = dnet_starts.len().div_ceil(num_chunks);
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(num_chunks);
    let mut idx = 0usize;
    while idx < dnet_starts.len() {
        let start = dnet_starts[idx];
        let next_idx = (idx + nets_per_chunk).min(dnet_starts.len());
        let end = if next_idx < dnet_starts.len() {
            dnet_starts[next_idx]
        } else {
            source.len()
        };
        ranges.push((start, end));
        idx = next_idx;
    }
    let parts: Result<Vec<rusteda_formats::spef::Spef>, rusteda_formats::spef::Error> = ranges
        .par_iter()
        .map(|&(start, end)| {
            let body = &source[start..end];
            let mut buf = String::with_capacity(header.len() + body.len());
            buf.push_str(header);
            buf.push_str(body);
            rusteda_formats::spef::read(&buf, limits)
        })
        .collect();
    let Ok(mut parts) = parts else {
        return serial();
    };
    let mut iter = parts.drain(..);
    let Some(mut merged) = iter.next() else {
        return serial();
    };
    let extra_nets: usize = iter.as_slice().iter().map(|p| p.nets.len()).sum();
    merged.nets.reserve(extra_nets);
    for mut part in iter {
        merged.nets.append(&mut part.nets);
        merged.coupling_records = merged
            .coupling_records
            .saturating_add(part.coupling_records);
        merged.node_count = merged.node_count.saturating_add(part.node_count);
        merged.element_count = merged.element_count.saturating_add(part.element_count);
    }
    if merged.validate(limits).is_err() {
        return serial();
    }
    Ok(merged)
}

fn load_parasitics_with(
    rev: &Revision,
    corners: &[String],
    release_after_bind: bool,
    si: Option<&ruststa::engine::analysis::ResourceLimits>,
) -> Result<Vec<std::sync::Arc<ruststa::engine::delay::spef::ParasiticInput>>, Error> {
    use rusteda_formats::spef::{CornerSetMetadata, Limits, Metadata};
    use ruststa::engine::delay::spef::ParasiticInput;
    use std::sync::Arc;
    if !rev.has_table("parasitics") {
        return Ok(Vec::new());
    }
    // `(corner, limits, section, earlier)` of every requested corner, `earlier` the position of
    // an earlier one with the same limits and byte-identical source.
    let requested: Vec<(String, Limits, u32, Option<usize>)>;
    let content_hash;
    {
        let rbin = rev.open_rbin("parasitics", "PARASIT", 1..=2)?;
        rbin.verify_hash()?;
        content_hash = rbin.content_hash();
        let bad_meta = |e: String| Error::input_rejected(format!("invalid PARASIT metadata: {e}"));
        // `(corner, limits, section)` of every corner of the table.
        let entries: Vec<(String, Limits, u32)> = if rbin.format_version() == 1 {
            let metadata = rbin.section_bytes(2)?;
            if metadata.len() > 4096 {
                return Err(Error::input_rejected(
                    "T0072: parasitic metadata budget exceeded",
                ));
            }
            let meta: Metadata =
                serde_json::from_slice(metadata).map_err(|e| bad_meta(e.to_string()))?;
            vec![(meta.corner, meta.limits, 1)]
        } else {
            let metadata = rbin.section_bytes(1)?;
            if metadata.len() > 64 * 4096 {
                return Err(Error::input_rejected(
                    "T0072: parasitic metadata budget exceeded",
                ));
            }
            let set: CornerSetMetadata =
                serde_json::from_slice(metadata).map_err(|e| bad_meta(e.to_string()))?;
            set.corners
                .into_iter()
                .enumerate()
                .map(|(i, c)| (c.corner, c.limits, i as u32 + 2))
                .collect()
        };
        let mut planned: Vec<(String, Limits, u32, Option<usize>)> = Vec::new();
        for (corner, limits, section) in entries {
            if !corners.is_empty() && !corners.contains(&corner) {
                continue;
            }
            // A section that cannot be read shares nothing; the parse below reports it.
            let bytes = rbin.section_bytes(section).ok();
            let earlier = planned.iter().position(|(_, l, s, _)| {
                *l == limits && bytes.is_some() && rbin.section_bytes(*s).ok() == bytes
            });
            planned.push((corner, limits, section, earlier));
        }
        requested = planned;
        // The map is released here, so that its pages no longer count towards this process
        // while the sources are parsed.
    }
    let mut out: Vec<Arc<ParasiticInput>> = Vec::with_capacity(requested.len());
    for (corner, limits, section, earlier) in requested {
        let data = match earlier.and_then(|i| out[i].data()) {
            Some(data) => data,
            None => {
                // The table verified above, mapped again for the pages of this section only.
                let rbin = rev.open_rbin("parasitics", "PARASIT", 1..=2)?;
                if rbin.content_hash() != content_hash {
                    return Err(Error::input_rejected(
                        "the PARASIT table changed while it was read",
                    ));
                }
                let source = std::str::from_utf8(rbin.section_bytes(section)?)
                    .map_err(|_| Error::input_rejected("SPEF table is not UTF-8"))?;
                let parsed = read_spef_parallel(source, limits);
                Arc::new(parsed.map_err(|e| Error::input_rejected(e.to_string()))?)
            }
        };
        let mut input = if release_after_bind {
            ParasiticInput::released_after_bind(corner, data)
        } else {
            ParasiticInput::new(corner, data)
        };
        if let Some(resources) = si
            && input.coupling_records() > 0
        {
            let rbin = rev.open_rbin("parasitics", "PARASIT", 1..=2)?;
            if rbin.content_hash() != content_hash {
                return Err(Error::input_rejected(
                    "the PARASIT table changed while it was read",
                ));
            }
            let caps = ruststa::engine::delay::crosstalk::extract_spef_couplings(
                rbin.section_bytes(section)?,
                resources,
            )
            .map_err(|e| Error::input_rejected(format!("{}: {}", e.code, e.message)))?;
            input = input.with_couplings(caps);
        }
        out.push(Arc::new(input));
    }
    Ok(out)
}

#[cfg(test)]
mod extracted_path_tests {
    use super::*;
    use ruststa::engine::{store::QueriedPathPoint, types::Tr};
    // STA-REQ-0707: an output port keeps its port identity but its incoming hop is a wire.
    #[test]
    fn output_port_hop_is_included_in_wire_breakdown() {
        let mut path = QueriedPath {
            handle: "path1".into(),
            rank_idx: 0,
            corner_idx: 0,
            corner_name: "tt".into(),
            endpoint_idx: 0,
            endpoint_name: "y".into(),
            check_kind: "setup".into(),
            path_group: "vclk".into(),
            launch_clock: "vclk".into(),
            capture_clock: "vclk".into(),
            slack: 1.0,
            arrival: 1.9,
            required: 2.9,
            check_value: 0.0,
            points: Vec::new(),
        };
        for (i, (kind, arrival, incr)) in [
            (PathPointKind::Port, 1.0, 1.0),
            (PathPointKind::Net, 1.1, 0.1),
            (PathPointKind::Cell, 1.6, 0.5),
            (PathPointKind::Port, 1.9, 0.3),
        ]
        .into_iter()
        .enumerate()
        {
            path.points.push(QueriedPathPoint {
                node: NodeId(i as u32),
                name: i.to_string(),
                tr: Tr::Rise,
                kind,
                arrival,
                incr_delay: incr,
                slew: 0.1,
            });
        }
        let (levels, cell, wire, _, _) = path_delay_breakdown(&path);
        assert_eq!(levels, 1);
        assert_eq!(cell, 0.5);
        assert_eq!(wire, 0.4);
        assert!((cell + wire - (path.arrival - path.points[0].arrival)).abs() < 1e-14);
    }
}
