// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Workspace command for corner power analysis.

use std::fmt::Write as _;
use std::time::Instant;

use rusteda_formats::sdc::Sdc;
use rusteda_workspace::{
    DiagCode, Diagnostic, Envelope, Error, RawJson, Severity, Workspace, exit,
};
use ruststa::engine::analysis::AnalysisOptions;
use ruststa::engine::input::constr::CornerLibs;
use ruststa::engine::input::netview::NetlistView;
use ruststa::engine::power::{
    Activity, ActivityInput, CornerPowerReport, Power, PowerError, PowerOptions, PowerReport,
    analyze_power, rbin, vcd,
};
use ruststa::engine::store::StaStore;
use ruststa::engine::types::{NetRow, NodeId};

use crate::args::{Format, PowerArgs};
use crate::ws_io::{
    analysis_error, compile_constraints, load_corner_libraries, load_parasitics_for_one_analysis,
    load_sdc_from_revision, map_store_error,
};

/// Diagnostic code emitted when corner power feedback propagation reaches its pass limit.
const CODE_POWER_FEEDBACK: DiagCode = DiagCode::of("T0153");

fn unsettled_feedback_diag(corner: &str, unsettled_feedback: usize) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        CODE_POWER_FEEDBACK,
        format!(
            "corner {corner} reached the feedback pass limit with {unsettled_feedback} activity rules still queued"
        ),
    )
}

pub(super) fn exec_power(
    ws: &Workspace,
    workspace: &str,
    args: &PowerArgs,
    format: Format,
    diags: &mut Vec<Diagnostic>,
) -> Result<(Envelope, Vec<String>, i32), Error> {
    let start = Instant::now();
    let rev = ws.revision(ws.resolve_query(&args.rev)?)?;
    let image = rusteda_workspace::netlist::open_rev(&rev)?;
    let frozen = rusteda_workspace::netlist::decode(&image)?;
    let requested = args.corner.as_slice();
    let libraries = load_corner_libraries(ws, &rev, requested, diags)?;
    let corners: Vec<_> = libraries
        .iter()
        .map(|(name, libs)| CornerLibs::new(name, libs))
        .collect();
    let corner_names: Vec<_> = libraries.iter().map(|(name, _)| name.clone()).collect();
    let sdc = if rev.has_table("constraints") {
        load_sdc_from_revision(&rev)?.0
    } else {
        Sdc::default()
    };
    let constraints = compile_constraints(&sdc, &frozen, &corners, diags)?;
    let scenarios = if let Ok(store) = StaStore::open_rev(&rev) {
        let scope = store.query_scope().map_err(map_store_error)?;
        if requested.is_empty() {
            scope.scenarios
        } else {
            scope
                .scenarios
                .into_iter()
                .filter(|s| {
                    corner_names
                        .iter()
                        .any(|c| c == &s.name || c == &s.pvt_corner)
                })
                .collect()
        }
    } else {
        Vec::new()
    };
    let rc_names: Vec<String> = if scenarios.is_empty() {
        corner_names.clone()
    } else {
        let mut names: Vec<String> = scenarios
            .iter()
            .filter_map(|s| s.rc_corner.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    };
    let timing = AnalysisOptions {
        parasitics: load_parasitics_for_one_analysis(&rev, &rc_names)?,
        scenarios,
        concurrent_corners: true,
        ..AnalysisOptions::default()
    };
    let activity = if let Some(path) = &args.vcd {
        ActivityInput::Vcd {
            path: path.clone(),
            scope: args.vcd_scope.clone(),
            window: vcd::Window {
                start: args.vcd_start,
                end: args.vcd_end,
            },
        }
    } else if let Some(path) = &args.saif {
        ActivityInput::Saif { path: path.clone() }
    } else {
        ActivityInput::Vectorless
    };
    let mut options = PowerOptions {
        activity,
        input_activity: args.input_activity,
        input_duty: args.input_duty,
        liberty_paths: args.lib.clone(),
        hierarchy: args.hierarchy,
        ..PowerOptions::default()
    };
    if !args.net_activity.is_empty() || !args.pin_activity.is_empty() {
        let view = NetlistView::without_libraries(&frozen)
            .map_err(|error| Error::input_rejected(error.to_string()))?;
        for entry in &args.net_activity {
            let (name, activity) = override_value(entry)?;
            let net = (0..view.num_nets())
                .map(|row| NetRow(row as u32))
                .find(|&net| view.net_name_str(net) == name)
                .ok_or_else(|| {
                    Error::input_rejected(format!("unknown activity override net {name:?}"))
                })?;
            if options.net_overrides.insert(net, activity).is_some() {
                return Err(Error::usage(format!(
                    "duplicate activity override for net {name:?}"
                )));
            }
        }
        for entry in &args.pin_activity {
            let (name, activity) = override_value(entry)?;
            let pin = (0..view.num_nodes())
                .map(|row| NodeId(row as u32))
                .find(|&pin| view.node_name_str(pin) == name)
                .ok_or_else(|| {
                    Error::input_rejected(format!("unknown activity override pin {name:?}"))
                })?;
            if options.pin_overrides.insert(pin, activity).is_some() {
                return Err(Error::usage(format!(
                    "duplicate activity override for pin {name:?}"
                )));
            }
        }
    }

    let mut report =
        analyze_power(&frozen, &corners, constraints, &timing, &options).map_err(|error| {
            match error {
                PowerError::Timing(timing_diags) => analysis_error(&timing_diags, diags),
                error => Error::input_rejected(error.to_string()),
            }
        })?;
    if let Some(path) = &args.out_rbin {
        rbin::write_file(path, &report, &options.limits).map_err(|error| match error {
            PowerError::Io(error) => Error::io(path, error),
            error => Error::input_rejected(error.to_string()),
        })?;
    }
    for corner in &report.corners {
        if corner.unsettled_feedback > 0 {
            diags.push(unsettled_feedback_diag(
                &corner.corner,
                corner.unsettled_feedback,
            ));
        }
    }
    if let Some(limit) = args.top_instances {
        for corner in &mut report.corners {
            corner.instances.sort_unstable_by(|a, b| {
                b.power
                    .total_w
                    .total_cmp(&a.power.total_w)
                    .then_with(|| a.name.cmp(&b.name))
            });
            corner.instances.truncate(limit);
        }
    }
    report.wall_ms = start.elapsed().as_secs_f64() * 1_000.0;

    let mut env = Envelope::new("ruststa power");
    env.workspace = Some(workspace.to_owned());
    env.rev = Some(rev.rev());
    env.set_scope(RawJson::new(
        &serde_json::json!({ "corners": corner_names }),
    )?)?;
    env.set_raw("activity_source", RawJson::new(&report.activity_source)?)?;
    env.set_raw("annotated_nets", RawJson::new(&report.annotated_nets)?)?;
    env.set_raw("wall_ms", RawJson::new(&report.wall_ms)?)?;
    let text = if format == Format::Json {
        if let [corner] = report.corners.as_slice() {
            single_corner(&mut env, corner)?;
        } else {
            env.set_raw("corners", RawJson::new(&report.corners)?)?;
        }
        Vec::new()
    } else {
        text_report(&report, args.top_instances.is_some())
            .lines()
            .map(str::to_owned)
            .collect()
    };
    Ok((env, text, exit::OK))
}

fn override_value(entry: &str) -> Result<(&str, Activity), Error> {
    let invalid = || {
        Error::usage(format!(
            "expected NAME,HZ,DUTY in activity override {entry:?}"
        ))
    };
    let (name_and_rate, duty) = entry.rsplit_once(',').ok_or_else(invalid)?;
    let (name, rate) = name_and_rate.rsplit_once(',').ok_or_else(invalid)?;
    let duty = duty.trim().parse::<f64>().map_err(|_| invalid())?;
    let rate = rate.trim().parse::<f64>().map_err(|_| invalid())?;
    if name.is_empty() || !(0.0..=1.0).contains(&duty) || !rate.is_finite() || rate < 0.0 {
        return Err(invalid());
    }
    Ok((name, Activity::from_density(duty, rate)))
}

fn single_corner(env: &mut Envelope, corner: &CornerPowerReport) -> Result<(), Error> {
    env.set_raw("corner", RawJson::new(&corner.corner)?)?;
    env.set_raw(
        "nominal_voltage_v",
        RawJson::new(&corner.nominal_voltage_v)?,
    )?;
    env.set_raw("total_internal_w", RawJson::new(&corner.total_internal_w)?)?;
    env.set_raw(
        "total_switching_w",
        RawJson::new(&corner.total_switching_w)?,
    )?;
    env.set_raw("total_leakage_w", RawJson::new(&corner.total_leakage_w)?)?;
    env.set_raw("total_power_w", RawJson::new(&corner.total_power_w)?)?;
    env.set_raw("groups", RawJson::new(&corner.groups)?)?;
    env.set_raw("instances", RawJson::new(&corner.instances)?)?;
    if !corner.hierarchy.is_empty() {
        env.set_raw("hierarchy", RawJson::new(&corner.hierarchy)?)?;
    }
    env.set_raw(
        "unsettled_feedback",
        RawJson::new(&corner.unsettled_feedback)?,
    )?;
    Ok(())
}

fn text_report(report: &PowerReport, show_instances: bool) -> String {
    let mut out = String::new();
    writeln!(out, "Power activity source  {}", report.activity_source).expect("write to string");
    for corner in &report.corners {
        let g = &corner.groups;
        writeln!(
            out,
            "\nCorner {} ({:.4} V)\n",
            corner.corner, corner.nominal_voltage_v
        )
        .expect("write to string");
        heading(&mut out, "Group");
        for (name, power) in [
            ("Sequential", g.sequential),
            ("Combinational", g.combinational),
            ("Clock", g.clock),
            ("Macro", g.macro_cells),
            ("Pad", g.pad),
            ("Total", g.total),
        ] {
            row(&mut out, name, power);
        }
        if !corner.hierarchy.is_empty() {
            out.push('\n');
            heading(&mut out, "Hierarchy");
            for item in &corner.hierarchy {
                row(&mut out, &item.name, item.groups.total);
            }
        }
        if show_instances && !corner.instances.is_empty() {
            out.push('\n');
            heading(&mut out, "Instance");
            for item in &corner.instances {
                row(&mut out, &item.name, item.power);
            }
        }
    }
    out
}

fn heading(out: &mut String, label: &str) {
    writeln!(
        out,
        "{label:<24}{:>15}{:>15}{:>15}{:>15}",
        "Internal (W)", "Switching (W)", "Leakage (W)", "Total (W)"
    )
    .expect("write to string");
    writeln!(out, "{:-<84}", "").expect("write to string");
}

fn row(out: &mut String, label: &str, power: Power) {
    writeln!(
        out,
        "{label:<24}{:>15.6e}{:>15.6e}{:>15.6e}{:>15.6e}",
        power.internal_w, power.switching_w, power.leakage_w, power.total_w
    )
    .expect("write to string");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsettled_feedback_warning_uses_valid_diag_code_without_panicking() {
        let diag = unsettled_feedback_diag("tt", 7);
        assert_eq!(diag.severity, Severity::Warning);
        assert_eq!(diag.code.as_str(), "T0153");
        assert!(diag.message.contains("tt"));
        assert!(diag.message.contains("7"));
    }
}
