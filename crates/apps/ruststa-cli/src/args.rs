// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Command-line argument parsing and pre-scanning for `ruststa` (`STA-REQ-0500` to `STA-REQ-0566`).

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Output format (`--format`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Format {
    #[default]
    Text,
    Json,
}

impl Format {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "text" => Some(Self::Text),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// Color control (`--color`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Color {
    #[default]
    Auto,
    Always,
    Never,
}

/// Progress control (`--progress`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Progress {
    #[default]
    Auto,
    Always,
    Never,
    Live,
    Log,
    Off,
}

/// Compute accelerator selection (`--device auto|cpu|gpu|metal|cuda`, default `auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum DeviceArg {
    #[default]
    Auto,
    Cpu,
    Gpu,
    Metal,
    Cuda,
}

impl DeviceArg {
    /// Resolves an optional CLI `--device` flag against `RUSTEDA_DEVICE` (default: `auto`).
    #[must_use]
    pub fn resolve(cli: Option<Self>) -> Self {
        if let Some(d) = cli {
            return d;
        }
        match std::env::var("RUSTEDA_DEVICE")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("cpu") => Self::Cpu,
            Some("gpu") => Self::Gpu,
            Some("auto") => Self::Auto,
            Some("metal" | "mps") => Self::Metal,
            Some("cuda" | "cuda-native") => Self::Cuda,
            _ => Self::Auto,
        }
    }

    /// Canonical lowercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
            Self::Auto => "auto",
            Self::Metal => "metal",
            Self::Cuda => "cuda",
        }
    }
}

/// Resolves an explicit subcommand `--backend` flag against global `--device` (and
/// `$RUSTEDA_DEVICE`, default `"cpu"`), rejecting conflicting explicit flags.
pub fn resolve_backend_arg(
    backend: Option<&str>,
    device: Option<DeviceArg>,
) -> Result<String, rusteda_workspace::Error> {
    match (backend, device) {
        (Some(b), Some(d)) => {
            let b_canon = match b {
                "cuda-native" => "cuda",
                "mps" => "metal",
                other => other,
            };
            if matches!(b_canon, "cpu" | "gpu" | "auto" | "metal" | "cuda") && b_canon != d.as_str()
            {
                return Err(rusteda_workspace::Error::usage(format!(
                    "conflicting backend options: --backend {b} and --device {}",
                    d.as_str()
                )));
            }
            Ok(b.to_string())
        }
        (Some(b), None) => Ok(b.to_string()),
        (None, dev) => Ok(DeviceArg::resolve(dev).as_str().to_string()),
    }
}

/// Precision choice (`--precision`, `STA-REQ-0503`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum PrecisionArg {
    #[default]
    F64,
    F32,
}

impl PrecisionArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::F64 => "f64",
            Self::F32 => "f32",
        }
    }
}

/// Storage mode (`--sta-store` / `--store`, `STA-REQ-0504`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum StoreArg {
    #[default]
    Full,
    Summary,
}

impl StoreArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Summary => "summary",
        }
    }
}

/// Verification method (`--method`, `STA-REQ-0520`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum CheckMethod {
    #[default]
    Independent,
    Full,
    Both,
}

impl CheckMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Independent => "independent",
            Self::Full => "full",
            Self::Both => "both",
        }
    }
}

/// Path / report check kind (`--kind`, `STA-REQ-0532`, `STA-REQ-0552`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum PathKind {
    Setup,
    Hold,
    #[default]
    Both,
}

/// Report section (`--section`, `STA-REQ-0551`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum ReportSection {
    Summary,
    Paths,
    Endpoints,
    Pins,
    Clocks,
    Checks,
    Unconstrained,
    Notes,
    /// Counts of the pin limit checks per corner and kind (`STA-REQ-0811`).
    Limits,
    /// Minimum pulse width rows, high and low (`STA-REQ-0811`).
    #[value(name = "pulse_width")]
    PulseWidth,
    /// Minimum period rows (`STA-REQ-0811`).
    #[value(name = "min_period")]
    MinPeriod,
    /// Design-rule rows: transition, capacitance and fanout (`STA-REQ-0811`).
    Drv,
    /// `max_transition` rows (`STA-REQ-0811`).
    #[value(name = "max_transition")]
    MaxTransition,
    /// `max_capacitance` rows (`STA-REQ-0811`).
    #[value(name = "max_capacitance")]
    MaxCapacitance,
    /// `max_fanout` rows (`STA-REQ-0811`).
    #[value(name = "max_fanout")]
    MaxFanout,
    /// Hold-violating endpoints with their worst hold paths, per corner (`STA-REQ-0830`).
    #[value(name = "hold_fix")]
    HoldFix,
}

/// How the constraint of a pulse check is chosen among the groups and the attribute of a pin
/// (`--pulse-groups`, `STA-REQ-0801`, `STA-REQ-0816`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PulseGroupsArg {
    /// The largest constraint of every group and the attribute (order-independent).
    #[value(name = "worst")]
    Worst,
    /// Per transition the last listed group that states it, else the attribute; a period reads
    /// its rise_constraint only.
    #[value(name = "last")]
    Last,
}

/// The clock pins whose pulse constraints are checked (`--pulse-pins`, `STA-REQ-0817`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PulsePinsArg {
    /// Every pin with pulse constraints that a clock reaches.
    #[value(name = "all")]
    All,
    /// Only pins where the clock ends; pins that pass their clock on through their cell (clock
    /// gaters, buffers) are counted, not checked.
    #[value(name = "clock-ends")]
    ClockEnds,
}

/// How the design-rule limits of a clock map to pins (`--clock-limits`, `STA-REQ-0808`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ClockLimitsArg {
    /// -clock_path limits on the clock network, -data_path limits on the data pins, a limit
    /// without either on both.
    #[value(name = "paths")]
    Paths,
    /// The data-path limit (-data_path, or neither option) on the whole clock domain, the clock
    /// network included; -clock_path limits alone are not applied (counted, T0144).
    #[value(name = "domain")]
    Domain,
}

/// The clock limit scope of `arg` (`STA-REQ-0808`).
#[must_use]
pub fn clock_limits(arg: ClockLimitsArg) -> ruststa::engine::limits::ClockLimitScope {
    use ruststa::engine::limits::ClockLimitScope;
    match arg {
        ClockLimitsArg::Paths => ClockLimitScope::Paths,
        ClockLimitsArg::Domain => ClockLimitScope::Domain,
    }
}

/// The pulse rules of `groups` and `pins` (`STA-REQ-0816`, `STA-REQ-0817`).
#[must_use]
pub fn pulse_rules(
    groups: PulseGroupsArg,
    pins: PulsePinsArg,
) -> ruststa::engine::limits::PulseRules {
    use ruststa::engine::limits::{PulseGroupRule, PulsePinScope, PulseRules};
    PulseRules {
        groups: match groups {
            PulseGroupsArg::Worst => PulseGroupRule::Worst,
            PulseGroupsArg::Last => PulseGroupRule::Last,
        },
        pins: match pins {
            PulsePinsArg::All => PulsePinScope::All,
            PulsePinsArg::ClockEnds => PulsePinScope::ClockEnds,
        },
    }
}

/// The wire model a timing command can require (`--require-wire-model`, `STA-REQ-0821`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WireModelArg {
    /// Extracted parasitics (SPEF) on every analyzed corner.
    #[value(name = "spef_rc")]
    SpefRc,
    /// Ideal wires.
    #[value(name = "ideal")]
    Ideal,
    /// Lumped wire-load models.
    #[value(name = "wireload_lumped")]
    WireloadLumped,
}

impl WireModelArg {
    /// The `scope.wire_model` name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SpefRc => "spef_rc",
            Self::Ideal => "ideal",
            Self::WireloadLumped => "wireload_lumped",
        }
    }
}

/// Pre-scanned global flags before full Clap parsing (`STA-REQ-0501`).
#[derive(Debug, Clone)]
pub struct PreScan {
    pub format: Format,
    pub invalid_format: Option<String>,
    pub workspace_raw: Option<String>,
    pub base_rev_raw: Option<String>,
    pub subcommand_hint: Option<String>,
    pub subcommand_name: Option<String>,
    pub quiet: bool,
}

/// Scans raw arguments before Clap so `--format json` is honoured even when Clap rejects arguments.
pub fn prescan(args: &[OsString]) -> PreScan {
    let mut format = Format::Text;
    let mut invalid_format = None;
    let mut workspace_raw = None;
    let mut base_rev_raw = None;
    let mut subcommand_hint = None;
    let mut subcommand_name = None;
    let mut quiet = false;

    let known_subcommands = [
        "run",
        "update",
        "check",
        "path",
        "inspect",
        "report",
        "power",
        "whatif",
        "completions",
    ];
    let mut i = 1;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if s == "--" {
            break;
        }
        if s == "-q" || s == "--quiet" {
            quiet = true;
        } else if s == "--format" {
            if let Some(next) = args.get(i + 1) {
                let val = next.to_string_lossy();
                match Format::parse_str(&val) {
                    Some(f) => format = f,
                    None => invalid_format = Some(val.into_owned()),
                }
                i += 2;
                continue;
            }
        } else if let Some(val) = s.strip_prefix("--format=") {
            match Format::parse_str(val) {
                Some(f) => format = f,
                None => invalid_format = Some(val.to_string()),
            }
        } else if s == "-w" || s == "--workspace" {
            if let Some(next) = args.get(i + 1) {
                workspace_raw = Some(next.to_string_lossy().into_owned());
                i += 2;
                continue;
            }
        } else if let Some(val) = s.strip_prefix("--workspace=") {
            workspace_raw = Some(val.to_string());
        } else if let Some(val) = s.strip_prefix("-w=") {
            workspace_raw = Some(val.to_string());
        } else if s == "--base-rev" {
            if let Some(next) = args.get(i + 1) {
                base_rev_raw = Some(next.to_string_lossy().into_owned());
                i += 2;
                continue;
            }
        } else if let Some(val) = s.strip_prefix("--base-rev=") {
            base_rev_raw = Some(val.to_string());
        } else if matches!(
            s.as_ref(),
            "--threads"
                | "--device"
                | "--color"
                | "--progress"
                | "--rev"
                | "--corner"
                | "--backend"
                | "--precision"
                | "--max-paths"
                | "--sta-store"
                | "--store"
                | "--tolerance"
                | "-m"
                | "--message"
                | "--method"
                | "--target"
                | "--to"
                | "--kind"
                | "--inst"
                | "--net"
                | "--pin"
                | "--section"
                | "--sort"
                | "--filter"
                | "--limit"
                | "--edits"
                | "--max-candidates"
                | "--max-edits"
                | "--max-state-gib"
                | "--timeout"
                | "--max-limit-rows"
                | "--require-wire-model"
                | "--target-margin"
                | "--lib"
                | "--vcd"
                | "--vcd-scope"
                | "--vcd-start"
                | "--vcd-end"
                | "--saif"
                | "--input-activity"
                | "--input-duty"
                | "--net-activity"
                | "--pin-activity"
                | "--out-rbin"
                | "--top-instances"
        ) {
            i += 2;
            continue;
        } else if !s.starts_with('-') && subcommand_hint.is_none() {
            if known_subcommands.contains(&s.as_ref()) {
                subcommand_name = Some(s.to_string());
                subcommand_hint = Some(format!("ruststa {s}"));
            } else {
                subcommand_hint = Some("ruststa".to_string());
            }
        }
        i += 1;
    }

    PreScan {
        format,
        invalid_format,
        workspace_raw,
        base_rev_raw,
        subcommand_hint,
        subcommand_name,
        quiet,
    }
}

/// Returns the Clap [`clap::Command`] definition for `ruststa`.
pub fn command() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}

/// Top-level `ruststa` CLI (`STA-REQ-0500`).
#[derive(Debug, Parser)]
#[command(
    name = "ruststa",
    about = "Static timing analysis on a RustEDA workspace",
    after_help = "Getting started:\n  ruststa run -w ws --base-rev rev1\n  ruststa --device auto run -w ws --base-rev rev1\n  ruststa report -w ws --rev HEAD --section summary",
    disable_version_flag = true
)]
pub struct Cli {
    /// Print version information and exit.
    #[arg(short = 'V', long = "version", global = true)]
    pub version: bool,

    /// Workspace directory (`-w, --workspace <DIR>`). Required except for `completions`.
    #[arg(short = 'w', long = "workspace", global = true, value_name = "DIR")]
    pub workspace: Option<PathBuf>,

    /// Output format (`text` or `json`).
    #[arg(long = "format", global = true, default_value_t = Format::Text, value_enum)]
    pub format: Format,

    /// Worker thread count (`0` = all available CPUs).
    #[arg(long = "threads", global = true, default_value_t = 0, value_name = "N")]
    pub threads: usize,

    /// Compute accelerator policy (`auto`, `cpu`, `gpu`, `metal`, `cuda`; default: `auto` or `$RUSTEDA_DEVICE`).
    #[arg(long = "device", global = true, value_enum)]
    pub device: Option<DeviceArg>,

    /// Suppress note diagnostics on stderr.
    #[arg(short = 'q', long = "quiet", global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Emit additional progress diagnostics on stderr.
    #[arg(short = 'v', long = "verbose", global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Terminal color policy.
    #[arg(long = "color", global = true, default_value_t = Color::Auto, value_enum)]
    pub color: Color,

    /// Progress reporting policy.
    #[arg(long = "progress", global = true, default_value_t = Progress::Auto, value_enum)]
    pub progress: Progress,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Subcommands of `ruststa` (`STA-REQ-0500`).
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run static timing analysis on a workspace revision and commit `sta.rbin`.
    #[command(
        after_help = "Examples:\n  ruststa run -w ws --base-rev rev1\n  ruststa --device auto run -w ws --base-rev rev1 --precision f64"
    )]
    Run(RunArgs),
    /// Incrementally update timing analysis from a base revision and commit `sta.rbin`.
    #[command(
        after_help = "Examples:\n  ruststa update -w ws --base-rev rev2\n  ruststa --device auto update -w ws --base-rev rev2 --verify-full"
    )]
    Update(UpdateArgs),
    /// Verify `sta.rbin` of a revision and commit `sta_check.json`.
    Check(CheckArgs),
    /// Query timing paths from `sta.rbin`.
    Path(PathArgs),
    /// Inspect instances, nets, pins, ports, paths, or selections.
    Inspect(InspectArgs),
    /// Render timing reports from `sta.rbin`.
    #[command(
        after_help = "Examples:\n  ruststa report -w ws --rev HEAD --section summary\n  ruststa report -w ws --rev HEAD --section endpoints --filter setup<0"
    )]
    Report(ReportArgs),
    /// Estimate static and dynamic power from a workspace revision.
    #[command(
        after_help = "Examples:\n  ruststa power -w ws --rev HEAD\n  ruststa power -w ws --rev HEAD --vcd sim.vcd --top-instances 10"
    )]
    Power(PowerArgs),
    /// Evaluate candidate netlist edits on a revision, read-only (`rusteda.edits.v1`).
    Whatif(WhatifArgs),
    /// Print shell completion script to stdout.
    Completions(CompletionsArgs),
}

impl Command {
    pub fn envelope_command_name(&self) -> &'static str {
        match self {
            Self::Run(_) => "ruststa run",
            Self::Update(_) => "ruststa update",
            Self::Check(_) => "ruststa check",
            Self::Path(_) => "ruststa path",
            Self::Inspect(_) => "ruststa inspect",
            Self::Report(_) => "ruststa report",
            Self::Power(_) => "ruststa power",
            Self::Whatif(_) => "ruststa whatif",
            Self::Completions(_) => "ruststa completions",
        }
    }

    pub fn is_mutation(&self) -> bool {
        matches!(self, Self::Run(_) | Self::Update(_) | Self::Check(_))
    }
}

/// Transition policy for common path pessimism removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CpprModeArg {
    SameTransition,
    SamePin,
}

/// Arguments for `ruststa run` (`STA-REQ-0502` to `STA-REQ-0509`).
#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Base revision to analyze (`rev<N>`; `HEAD` is rejected on mutations).
    #[arg(long = "base-rev", value_name = "REV")]
    pub base_rev: String,

    /// Corner name(s) to analyze (repeatable; defaults to all corners in the revision).
    #[arg(long = "corner", value_delimiter = ',', value_name = "NAME")]
    pub corners: Vec<String>,

    /// Analyze a named PVT and RC pair. Repeat to select a matrix.
    #[arg(
        long = "scenario",
        value_name = "NAME=PVT[:RC]",
        conflicts_with = "corners"
    )]
    pub scenarios: Vec<String>,

    /// Annotate a named RC corner from a SPEF source. Repeat for multiple RC corners.
    #[arg(long = "rc-corner", value_name = "NAME=FILE")]
    pub rc_corners: Vec<String>,

    /// Annotate a corner from a raw SPEF source, including coupling records for SI.
    #[arg(long = "spef-file", value_name = "CORNER=FILE")]
    pub spef_files: Vec<String>,

    /// Read and record timing constraints from this SDC file.
    #[arg(long, value_name = "FILE")]
    pub sdc: Option<PathBuf>,

    /// Enable common path pessimism removal for propagated clocks (the default).
    #[arg(long, conflicts_with = "no_cppr")]
    pub cppr: bool,

    /// Disable common path pessimism removal for propagated clocks.
    #[arg(long)]
    pub no_cppr: bool,

    /// Require the same transition or only the same pin for CPPR.
    #[arg(long, value_enum, default_value_t = CpprModeArg::SameTransition)]
    pub cppr_mode: CpprModeArg,

    /// Analyze switching-window overlap and capacitive coupling.
    #[arg(long)]
    pub crosstalk: bool,

    /// Use Liberty CCS waveforms where available for extracted resistive nets.
    #[arg(long)]
    pub ccs: bool,

    /// Supplement timing with raw Liberty CCS data from this file. Repeat for multiple libraries.
    #[arg(long = "ccs-lib", value_name = "FILE")]
    pub ccs_libs: Vec<PathBuf>,

    /// Propagation backend (`cpu`, `gpu`, `auto`, `metal`, `cuda`).
    #[arg(long = "backend", value_name = "BACKEND")]
    pub backend: Option<String>,

    /// Floating-point precision (`f64` or `f32`).
    #[arg(long = "precision", default_value_t = PrecisionArg::F64, value_enum)]
    pub precision: PrecisionArg,

    /// Maximum number of ranked setup and hold paths to store per corner.
    #[arg(long = "max-paths", default_value_t = 5, value_name = "N")]
    pub max_paths: usize,

    /// Limit of the estimated propagation state of one corner, in GiB (`T0023` above it).
    #[arg(long = "max-state-gib", default_value_t = 16.0, value_name = "GIB")]
    pub max_state_gib: f64,

    /// Analyze the corners at once already with one worker thread per corner (by default only
    /// with two per corner); the results are the same, the peak memory holds the states of the
    /// corners together, within `--max-state-gib` (`STA-REQ-0024`).
    #[arg(long = "concurrent-corners")]
    pub concurrent_corners: bool,

    /// Rows kept per corner and check kind in the `limits` table; every check is counted
    /// (`STA-REQ-0810`).
    #[arg(
        long = "max-limit-rows",
        default_value_t = ruststa::engine::limits::DEFAULT_MAX_LIMIT_ROWS,
        value_name = "N"
    )]
    pub max_limit_rows: usize,

    /// Fail with `T0135` unless every analyzed corner uses this wire model (`spef_rc`, `ideal`,
    /// `wireload_lumped`; `STA-REQ-0821`).
    #[arg(long = "require-wire-model", value_enum, value_name = "MODEL")]
    pub require_wire_model: Option<WireModelArg>,

    /// Pulse constraint of a pin among its `min_pulse_width`/`minimum_period` groups and
    /// attributes: `worst` (the largest) or `last` (the last listed group stating it, else the
    /// attribute; periods read the rise_constraint; `STA-REQ-0816`).
    #[arg(
        long = "pulse-groups",
        value_enum,
        default_value_t = PulseGroupsArg::Worst,
        value_name = "RULE"
    )]
    pub pulse_groups: PulseGroupsArg,

    /// Clock pins whose pulse constraints are checked: `all`, or `clock-ends` (pins that pass
    /// their clock on through their cell are counted, not checked; `STA-REQ-0817`).
    #[arg(
        long = "pulse-pins",
        value_enum,
        default_value_t = PulsePinsArg::All,
        value_name = "SCOPE"
    )]
    pub pulse_pins: PulsePinsArg,

    /// How a clock's design-rule limits map to pins: `paths` (-clock_path on the clock network,
    /// -data_path on the data pins) or `domain` (the data-path limit on the whole domain;
    /// -clock_path alone not applied; `STA-REQ-0808`).
    #[arg(
        long = "clock-limits",
        value_enum,
        default_value_t = ClockLimitsArg::Paths,
        value_name = "SCOPE"
    )]
    pub clock_limits: ClockLimitsArg,

    /// Storage mode for `sta.rbin` (`full` or `summary`).
    #[arg(
        long = "sta-store",
        visible_alias = "store",
        default_value_t = StoreArg::Full,
        value_enum
    )]
    pub sta_store: StoreArg,

    /// Also run independent timing verification in the same revision.
    #[arg(long = "check")]
    pub check: bool,

    /// Tolerance in nanoseconds for `--check`.
    #[arg(long = "tolerance", value_name = "NS")]
    pub tolerance: Option<f64>,

    /// Commit message recorded in `meta.json` and `history.jsonl`.
    #[arg(short = 'm', long = "message", value_name = "TEXT")]
    pub message: Option<String>,
}

/// Arguments for `ruststa update` (`STA-REQ-0510` to `STA-REQ-0515`).
#[derive(Debug, Clone, Args)]
pub struct UpdateArgs {
    /// Base revision (`rev<N>`; `HEAD` is rejected on mutations).
    #[arg(long = "base-rev", value_name = "REV")]
    pub base_rev: String,

    /// Corner name(s) to analyze.
    #[arg(long = "corner", value_delimiter = ',', value_name = "NAME")]
    pub corners: Vec<String>,

    /// Propagation backend (`cpu`, `gpu`, `auto`, `metal`, `cuda`).
    #[arg(long = "backend", value_name = "BACKEND")]
    pub backend: Option<String>,

    /// Floating-point precision (`f64` or `f32`).
    #[arg(long = "precision", default_value_t = PrecisionArg::F64, value_enum)]
    pub precision: PrecisionArg,

    /// Maximum number of ranked setup and hold paths to store per corner.
    #[arg(long = "max-paths", default_value_t = 5, value_name = "N")]
    pub max_paths: usize,

    /// Limit of the estimated propagation state of one corner, in GiB (`T0023` above it).
    #[arg(long = "max-state-gib", default_value_t = 16.0, value_name = "GIB")]
    pub max_state_gib: f64,

    /// Rows kept per corner and check kind in the `limits` table; every check is counted
    /// (`STA-REQ-0810`).
    #[arg(
        long = "max-limit-rows",
        default_value_t = ruststa::engine::limits::DEFAULT_MAX_LIMIT_ROWS,
        value_name = "N"
    )]
    pub max_limit_rows: usize,

    /// Fail with `T0135` unless every analyzed corner uses this wire model (`spef_rc`, `ideal`,
    /// `wireload_lumped`; `STA-REQ-0821`).
    #[arg(long = "require-wire-model", value_enum, value_name = "MODEL")]
    pub require_wire_model: Option<WireModelArg>,

    /// Pulse constraint of a pin among its `min_pulse_width`/`minimum_period` groups and
    /// attributes: `worst` (the largest) or `last` (the last listed group stating it, else the
    /// attribute; periods read the rise_constraint; `STA-REQ-0816`).
    #[arg(
        long = "pulse-groups",
        value_enum,
        default_value_t = PulseGroupsArg::Worst,
        value_name = "RULE"
    )]
    pub pulse_groups: PulseGroupsArg,

    /// Clock pins whose pulse constraints are checked: `all`, or `clock-ends` (pins that pass
    /// their clock on through their cell are counted, not checked; `STA-REQ-0817`).
    #[arg(
        long = "pulse-pins",
        value_enum,
        default_value_t = PulsePinsArg::All,
        value_name = "SCOPE"
    )]
    pub pulse_pins: PulsePinsArg,

    /// How a clock's design-rule limits map to pins: `paths` (-clock_path on the clock network,
    /// -data_path on the data pins) or `domain` (the data-path limit on the whole domain;
    /// -clock_path alone not applied; `STA-REQ-0808`).
    #[arg(
        long = "clock-limits",
        value_enum,
        default_value_t = ClockLimitsArg::Paths,
        value_name = "SCOPE"
    )]
    pub clock_limits: ClockLimitsArg,

    /// Storage mode for `sta.rbin` (`full` or `summary`).
    #[arg(
        long = "sta-store",
        visible_alias = "store",
        default_value_t = StoreArg::Full,
        value_enum
    )]
    pub sta_store: StoreArg,

    /// Also run independent timing verification in the same revision.
    #[arg(long = "check")]
    pub check: bool,

    /// Tolerance in nanoseconds for `--check`.
    #[arg(long = "tolerance", value_name = "NS")]
    pub tolerance: Option<f64>,

    /// Verify incremental update against a full recomputation.
    #[arg(long = "verify-full")]
    pub verify_full: bool,

    /// Commit message recorded in `meta.json` and `history.jsonl`.
    #[arg(short = 'm', long = "message", value_name = "TEXT")]
    pub message: Option<String>,
}

/// Arguments for `ruststa check` (`STA-REQ-0520` to `STA-REQ-0529`).
#[derive(Debug, Clone, Args)]
pub struct CheckArgs {
    /// Base revision whose `sta` table will be verified (`rev<N>`).
    #[arg(long = "base-rev", value_name = "REV")]
    pub base_rev: String,

    /// Verification method (`independent`, `full`, `both`).
    #[arg(long = "method", default_value_t = CheckMethod::Independent, value_enum)]
    pub method: CheckMethod,

    /// Tolerance in nanoseconds (`> 0` and finite).
    #[arg(long = "tolerance", value_name = "NS")]
    pub tolerance: Option<f64>,

    /// Commit message recorded in `meta.json` and `history.jsonl`.
    #[arg(short = 'm', long = "message", value_name = "TEXT")]
    pub message: Option<String>,
}

/// Arguments for `ruststa path` (`STA-REQ-0530` to `STA-REQ-0539`).
#[derive(Debug, Clone, Args)]
pub struct PathArgs {
    /// Revision to query (`rev<N>` or `HEAD`).
    #[arg(long = "rev", default_value = "HEAD", value_name = "REV")]
    pub rev: String,

    /// Handle target (`path<N>`, `pin<N>`, `port<N>`).
    #[arg(long = "target", value_delimiter = ',', value_name = "HANDLE")]
    pub targets: Vec<String>,

    /// Endpoint pin or port name (`--to <NAME>`).
    #[arg(long = "to", value_delimiter = ',', value_name = "NAME")]
    pub to: Vec<String>,

    /// Path check kind (`setup`, `hold`, `both`).
    #[arg(long = "kind", default_value_t = PathKind::Both, value_enum)]
    pub kind: PathKind,

    /// Corner to query (defaults to worst setup corner).
    #[arg(long = "corner", value_name = "NAME")]
    pub corner: Option<String>,

    /// Print full precision values without rounding in text mode.
    #[arg(long = "exact")]
    pub exact: bool,
}

/// Arguments for `ruststa inspect` (`STA-REQ-0540` to `STA-REQ-0549`).
#[derive(Debug, Clone, Args)]
pub struct InspectArgs {
    /// Revision to query (`rev<N>` or `HEAD`).
    #[arg(long = "rev", default_value = "HEAD", value_name = "REV")]
    pub rev: String,

    /// Handle target (`sel<N>`, `inst<N>`, `net<N>`, `pin<N>`, `port<N>`, `path<N>`).
    #[arg(long = "target", value_delimiter = ',', value_name = "HANDLE")]
    pub targets: Vec<String>,

    /// Instance name (`--inst <NAME>`).
    #[arg(long = "inst", value_name = "NAME")]
    pub inst: Option<String>,

    /// Net name (`--net <NAME>`).
    #[arg(long = "net", value_name = "NAME")]
    pub net: Option<String>,

    /// Pin or port name (`--pin <NAME>`).
    #[arg(long = "pin", value_name = "NAME")]
    pub pin: Option<String>,

    /// Corner to inspect (defaults to worst setup corner).
    #[arg(long = "corner", value_name = "NAME")]
    pub corner: Option<String>,
}

/// Arguments for `ruststa report` (`STA-REQ-0550` to `STA-REQ-0560`).
#[derive(Debug, Clone, Args)]
pub struct ReportArgs {
    /// Revision to query (`rev<N>` or `HEAD`).
    #[arg(long = "rev", default_value = "HEAD", value_name = "REV")]
    pub rev: String,

    /// Report sections to include (`summary`, `paths`, `endpoints`, `pins`, `clocks`, `checks`,
    /// `unconstrained`, `notes`, `limits`, `pulse_width`, `min_period`, `drv`, `max_transition`,
    /// `max_capacitance`, `max_fanout`, `hold_fix`).
    #[arg(
        long = "section",
        value_enum,
        value_delimiter = ',',
        value_name = "SECTION"
    )]
    pub sections: Vec<ReportSection>,

    /// Path check kind (`setup`, `hold`, `both`).
    #[arg(long = "kind", default_value_t = PathKind::Both, value_enum)]
    pub kind: PathKind,

    /// Corner to report (defaults to worst setup corner).
    #[arg(long = "corner", value_name = "NAME")]
    pub corner: Option<String>,

    /// Sort key for tabular sections (`slack`, `arrival`, `required`, `endpoint`, `pin`, `net`, `cap`, `slew`, `fanout`, `period`, `name`).
    #[arg(long = "sort", value_name = "KEY")]
    pub sort: Option<String>,

    /// Reverse the sort order.
    #[arg(long = "reverse")]
    pub reverse: bool,

    /// Filter expression (`violating`, `slack<X`, `setup<X`, `hold<X`, `clock=<NAME>`,
    /// `kind=setup|hold`, `endpoint~<SUBSTR>`, `pin~<SUBSTR>`). With `--kind setup` or `--kind hold`
    /// the endpoint filters and sorting use that slack only.
    #[arg(long = "filter", value_name = "EXPR")]
    pub filter: Option<String>,

    /// Maximum rows per tabular section.
    #[arg(long = "limit", value_name = "N")]
    pub limit: Option<usize>,

    /// Hold slack target of `--section hold_fix`: endpoints below it are listed, with the delay
    /// they need to reach it (ns, default 0; `STA-REQ-0830`).
    #[arg(long = "target-margin", default_value_t = 0.0, value_name = "NS")]
    pub target_margin: f64,

    /// Print full precision values without rounding in text mode.
    #[arg(long = "exact")]
    pub exact: bool,
}

/// Arguments for `ruststa power`.
#[derive(Debug, Clone, Args)]
pub struct PowerArgs {
    /// Revision to analyze (`rev<N>` or `HEAD`).
    #[arg(long, default_value = "HEAD", value_name = "REV")]
    pub rev: String,

    /// Liberty corner to analyze. The default covers every corner.
    #[arg(long, value_name = "NAME")]
    pub corner: Option<String>,

    /// Raw Liberty supplement, matched by library name. Repeat for multiple libraries.
    #[arg(long, value_name = "PATH")]
    pub lib: Vec<PathBuf>,

    /// VCD waveform to measure.
    #[arg(long, value_name = "PATH", conflicts_with = "saif")]
    pub vcd: Option<PathBuf>,

    /// Slash-separated path to the design in the VCD, for example tb/dut.
    #[arg(long, requires = "vcd", value_name = "PREFIX")]
    pub vcd_scope: Option<String>,

    /// First VCD timestamp tick to measure.
    #[arg(long, requires = "vcd", default_value_t = 0, value_name = "TICK")]
    pub vcd_start: u64,

    /// Last VCD timestamp tick to measure. Defaults to the end of the dump.
    #[arg(long, requires = "vcd", value_name = "TICK")]
    pub vcd_end: Option<u64>,

    /// SAIF activity file to measure.
    #[arg(long, value_name = "PATH")]
    pub saif: Option<PathBuf>,

    /// Default primary input transitions per cycle of the fastest clock.
    #[arg(long, default_value_t = 0.1)]
    pub input_activity: f64,

    /// Default fraction of time a primary input is high, from 0 to 1.
    #[arg(long, default_value_t = 0.5)]
    pub input_duty: f64,

    /// Override a net's activity. Give its name, transitions per second, and duty.
    #[arg(long, value_name = "NAME,HZ,DUTY")]
    pub net_activity: Vec<String>,

    /// Override a pin's activity. Give its canonical instance/pin or port name, rate in Hz, and duty.
    #[arg(long, value_name = "NAME,HZ,DUTY")]
    pub pin_activity: Vec<String>,

    /// Write every analyzed corner and instance to a binary power table.
    #[arg(long, value_name = "PATH")]
    pub out_rbin: Option<PathBuf>,

    /// Include inclusive totals for named hierarchical instances.
    #[arg(long)]
    pub hierarchy: bool,

    /// Limit displayed instances to the N highest-power rows per corner.
    #[arg(long, value_name = "N")]
    pub top_instances: Option<usize>,
}

/// Arguments for `ruststa whatif` (`STA-REQ-0620` to `STA-REQ-0628`).
#[derive(Debug, Clone, Args)]
pub struct WhatifArgs {
    /// Revision whose netlist the edits apply to (`rev<N>` or `HEAD`).
    #[arg(long = "rev", default_value = "HEAD", value_name = "REV")]
    pub rev: String,

    /// Edit file in the `rusteda.edits.v1` format.
    #[arg(long = "edits", value_name = "FILE")]
    pub edits: PathBuf,

    /// Corner name(s) to analyze (defaults to all corners in the revision).
    #[arg(long = "corner", value_delimiter = ',', value_name = "NAME")]
    pub corners: Vec<String>,

    /// Maximum number of candidates in the edit file (at most 1024).
    #[arg(long = "max-candidates", default_value_t = 64, value_name = "N")]
    pub max_candidates: usize,

    /// Maximum number of base edits and of edits per candidate (at most 4096).
    #[arg(long = "max-edits", default_value_t = 256, value_name = "N")]
    pub max_edits: usize,

    /// Limit of the estimated state of the timing sessions, in GiB (`T0023` above it).
    #[arg(long = "max-state-gib", default_value_t = 16.0, value_name = "GIB")]
    pub max_state_gib: f64,

    /// Wall-clock budget in seconds; candidates beyond it are not evaluated (`T0108`, exit 5).
    #[arg(long = "timeout", value_name = "SECONDS")]
    pub timeout: Option<f64>,

    /// Fail with `T0135` unless every analyzed corner uses this wire model (`STA-REQ-0821`).
    #[arg(long = "require-wire-model", value_enum, value_name = "MODEL")]
    pub require_wire_model: Option<WireModelArg>,
}

/// Arguments for `ruststa completions` (`STA-REQ-0565`).
#[derive(Debug, Clone, Args)]
pub struct CompletionsArgs {
    /// Target shell (`bash`, `zsh`, `fish`, `elvish`, `powershell`). Inferred from `$SHELL` if omitted.
    #[arg(value_name = "SHELL")]
    pub shell: Option<String>,
}
