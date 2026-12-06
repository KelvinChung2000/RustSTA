// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! The `ruststa run` command (`STA-REQ-0302`); `ruststa update` is in [`crate::update`].

use rusteda_workspace::text::next_line;
use rusteda_workspace::{
    BaseRev, Diagnostic, Envelope, Error, Invocation, JsonObject, Rev, Workspace, exit,
};
use ruststa::engine::store::StaStore;

use crate::args::{CheckMethod, DeviceArg, RunArgs, resolve_backend_arg};
use crate::check::{validate_tolerance, verify_sta_store};
use crate::phases::PhaseLog;
use crate::run_inputs::{RunInputs, stage_sdc};
use crate::ws_io::{
    StaRunOptions, TimingTables, json_object_to_map, map_store_error, parse_backend,
    run_sta_on_revision_with, top_paths_from_store, validate_limit_rows,
};

fn fmt_opt_ns(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{x:.3} ns"),
        None => "n/a".to_string(),
    }
}

fn fmt_opt_count(v: Option<u64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "unchecked".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_run_text_lines(
    verb: &str,
    new_rev: Rev,
    base_rev: Rev,
    scope: &JsonObject,
    completeness: &JsonObject,
    metrics: &JsonObject,
    top_paths: &[JsonObject],
    next_actions: &[String],
) -> Vec<String> {
    let scope_v: serde_json::Value =
        serde_json::from_str(scope.to_raw().as_str()).unwrap_or_default();
    let comp_v: serde_json::Value =
        serde_json::from_str(completeness.to_raw().as_str()).unwrap_or_default();
    let met_v: serde_json::Value =
        serde_json::from_str(metrics.to_raw().as_str()).unwrap_or_default();

    let mut lines = Vec::new();
    lines.push(format!("{new_rev}  {verb}  (base {base_rev})"));

    let primary_corner = scope_v["corner"].as_str().unwrap_or("default");
    let corners_str = scope_v["corners"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| primary_corner.to_string());
    let wire_model = scope_v["wire_model"].as_str().unwrap_or("ideal");
    let backend = scope_v["backend"].as_str().unwrap_or("cpu");
    let precision = scope_v["precision"].as_str().unwrap_or("f64");
    lines.push(format!(
        "  corners:   {corners_str}  wire={wire_model}  backend={backend} ({precision})"
    ));

    let constrained = comp_v["constrained_endpoints"].as_u64().unwrap_or(0);
    let unconstrained = comp_v["unconstrained_endpoints"].as_u64().unwrap_or(0);
    let clocks = comp_v["clock_domains"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if clocks.is_empty() {
        lines.push(format!(
            "  endpoints: {constrained} constrained, {unconstrained} unconstrained"
        ));
    } else {
        lines.push(format!(
            "  endpoints: {constrained} constrained, {unconstrained} unconstrained  clocks=[{clocks}]"
        ));
    }

    let wns = fmt_opt_ns(met_v["wns_ns"].as_f64());
    let tns = fmt_opt_ns(met_v["tns_ns"].as_f64());
    let worst_setup = fmt_opt_ns(met_v["worst_setup_slack_ns"].as_f64());
    let setup_viol = met_v["violating_endpoints"].as_u64().unwrap_or(0);
    lines.push(format!(
        "  setup:     WNS={wns}  TNS={tns}  violating={setup_viol}  worst={worst_setup}"
    ));

    let whs = fmt_opt_ns(met_v["whs_ns"].as_f64());
    let ths = fmt_opt_ns(met_v["ths_ns"].as_f64());
    let worst_hold = fmt_opt_ns(met_v["worst_hold_slack_ns"].as_f64());
    let hold_viol = met_v["hold_violating_endpoints"].as_u64().unwrap_or(0);
    lines.push(format!(
        "  hold:      WHS={whs}  THS={ths}  violating={hold_viol}  worst={worst_hold}"
    ));

    let drv_status = met_v["drv_status"].as_str().unwrap_or("unchecked");
    let max_tran = fmt_opt_count(met_v["max_transition_violating"].as_u64());
    let max_cap = fmt_opt_count(met_v["max_capacitance_violating"].as_u64());
    let max_fanout = fmt_opt_count(met_v["max_fanout_violating"].as_u64());
    let mpw = fmt_opt_count(met_v["min_pulse_width_violating"].as_u64());
    let min_per = fmt_opt_count(met_v["min_period_violating"].as_u64());
    lines.push(format!(
        "  drv:       status={drv_status}  max_tran={max_tran}  max_cap={max_cap}  max_fanout={max_fanout}  mpw={mpw}  min_period={min_per}"
    ));

    if !top_paths.is_empty() {
        lines.push("  top paths:".to_string());
        for tp in top_paths {
            let v: serde_json::Value =
                serde_json::from_str(tp.to_raw().as_str()).unwrap_or_default();
            let handle = v["handle"].as_str().unwrap_or("path");
            let kind = v["kind"].as_str().unwrap_or("setup");
            let slack = fmt_opt_ns(v["slack_ns"].as_f64());
            let levels = v["logic_levels"].as_u64().unwrap_or(0);
            let start = v["startpoint"].as_str().unwrap_or("?");
            let end = v["endpoint"].as_str().unwrap_or("?");
            lines.push(format!(
                "    {handle:<7} {kind:<5} slack={slack:<11} levels={levels:<3} {start} -> {end}"
            ));
        }
    }

    for next in next_actions {
        lines.push(next_line(next));
    }
    lines
}

/// `--max-state-gib` must be a finite positive number (`STA-REQ-0024`).
pub(crate) fn validate_state_gib(gib: f64) -> Result<(), Error> {
    if gib.is_finite() && gib > 0.0 {
        Ok(())
    } else {
        Err(Error::usage("--max-state-gib must be a finite number > 0"))
    }
}

/// Executes `ruststa run`.
pub fn exec_run(
    ws: &Workspace,
    ws_arg: &str,
    args: &RunArgs,
    device: Option<DeviceArg>,
    inv: &Invocation,
    diags: &mut Vec<Diagnostic>,
) -> Result<(Envelope, Vec<String>, i32), Error> {
    if let Err(err) = validate_tolerance(args.tolerance)
        .and_then(|()| validate_state_gib(args.max_state_gib))
        .and_then(|()| validate_limit_rows(args.max_limit_rows))
    {
        let parsed = BaseRev::parse(&args.base_rev).ok().map(|b| b.rev());
        let _ = ws.log_rejected(inv, parsed, &err);
        return Err(err);
    }
    let backend_arg = match resolve_backend_arg(args.backend.as_deref(), device) {
        Ok(b) => b,
        Err(err) => {
            let parsed = BaseRev::parse(&args.base_rev).ok().map(|b| b.rev());
            let _ = ws.log_rejected(inv, parsed, &err);
            return Err(err);
        }
    };
    if let Err(err) = parse_backend(&backend_arg) {
        let parsed = BaseRev::parse(&args.base_rev).ok().map(|b| b.rev());
        let _ = ws.log_rejected(inv, parsed, &err);
        return Err(err);
    }

    let base: BaseRev = match ws.resolve_base(&args.base_rev) {
        Ok(b) => b,
        Err(err) => {
            let parsed = BaseRev::parse(&args.base_rev).ok().map(|b| b.rev());
            let _ = ws.log_rejected(inv, parsed, &err);
            return Err(err);
        }
    };

    let mut txn = ws.begin(base, inv)?;
    let inputs = match RunInputs::from_args(args) {
        Ok(inputs) => inputs,
        Err(err) => {
            let _ = txn.reject(&err);
            return Err(err);
        }
    };
    let opts = StaRunOptions {
        corners: args.corners.clone(),
        backend_arg,
        precision: args.precision,
        max_paths: args.max_paths,
        store_mode: args.sta_store,
        max_state_gib: args.max_state_gib,
        max_limit_rows: args.max_limit_rows,
        require_wire_model: args.require_wire_model,
        pulse_rules: crate::args::pulse_rules(args.pulse_groups, args.pulse_pins),
        clock_limits: crate::args::clock_limits(args.clock_limits),
        concurrent_corners: args.concurrent_corners,
        inputs,
    };

    let step_res = (|| {
        let base_rev = txn.base().clone();
        if let Some(sdc) = &opts.inputs.sdc {
            stage_sdc(&mut txn, sdc)?;
        }
        let mut upstream_names = vec!["netlist", "constraints"];
        if base_rev.has_table("parasitics") {
            upstream_names.push("parasitics");
        }
        let corner_lib_tables: Vec<String>;
        let pvt = opts.inputs.pvt_names(&args.corners);
        if pvt.is_empty() {
            upstream_names.push("libraries");
        } else {
            corner_lib_tables = pvt.iter().map(|c| format!("libraries.{c}")).collect();
            for s in &corner_lib_tables {
                upstream_names.push(s.as_str());
            }
        }
        let upstream = txn.upstream(&upstream_names)?;
        let log = PhaseLog::get();
        // The pin limit table of the same analysis, with the same inputs (`STA-REQ-0806`), staged
        // as soon as it is built, so that it is not held while the timing table is built.
        let TimingTables {
            store: store_data,
            crosstalk,
            scope,
            completeness: comp,
            metrics,
        } = run_sta_on_revision_with(ws, &base_rev, &opts, diags, &mut |limits| {
            PhaseLog::time(log, "stage_limits", || {
                limits.stage_to_txn(&mut txn, upstream.clone())
            })
            .map(drop)
        })?;
        PhaseLog::time(log, "stage_store", || {
            store_data.stage_to_txn(&mut txn, upstream)
        })?;
        if opts.inputs.crosstalk {
            let bytes = serde_json::to_vec(&crosstalk)
                .map_err(|e| Error::internal(format!("serialize crosstalk report: {e}")))?;
            let upstream = txn.upstream(&["sta"])?;
            txn.add_bytes("crosstalk", "crosstalk.json", &bytes, upstream)?;
        }

        // The staged table is the in-memory one: queried in place, never encoded twice.
        let opened_store = PhaseLog::time(log, "reopen_store", || {
            StaStore::from_data(store_data).map_err(map_store_error)
        })?;
        let (top_paths, truncated_paths) = PhaseLog::time(log, "top_paths", || {
            top_paths_from_store(&opened_store, args.max_paths)
        })?;

        let check_res = if args.check {
            let res = verify_sta_store(
                ws,
                &base_rev,
                &opened_store,
                CheckMethod::Independent,
                args.tolerance,
                diags,
            )?;
            let check_upstream = txn.upstream(&["sta", "netlist", "constraints", "libraries"])?;
            let check_bytes = format!("{}\n", res.check_table_json.to_raw().as_str());
            txn.add_bytes(
                "sta_check",
                "sta_check.json",
                check_bytes.as_bytes(),
                check_upstream,
            )?;
            txn.set_status("sta_check", "verdict", res.verdict)?;
            txn.set_status("sta_check", "timing_check", res.verdict)?;
            txn.set_exit(res.exit_code)?;
            Some(res)
        } else {
            None
        };

        if let Some(msg) = &args.message {
            txn.set_message(msg.clone());
        }

        Ok((
            scope,
            comp,
            metrics,
            top_paths,
            truncated_paths,
            check_res,
            crosstalk,
        ))
    })();

    let (scope, comp, metrics, top_paths, truncated_paths, check_res, crosstalk) = match step_res {
        Ok(v) => v,
        Err(err) => {
            let _ = txn.reject(&err);
            return Err(err);
        }
    };

    let committed = PhaseLog::time(PhaseLog::get(), "commit", || {
        txn.commit(json_object_to_map(&metrics))
    })?;
    diags.extend(committed.warnings);

    let mut env = Envelope::new("ruststa run");
    env.workspace = Some(ws_arg.to_string());
    env.base_rev = Some(base.rev());
    env.new_rev = Some(committed.rev);
    env.set_scope(scope.clone())?;
    env.set_completeness(comp.clone())?;
    env.set_metrics(metrics.clone())?;
    env.set("top_paths", &top_paths)?;
    env.set("truncated_paths", &truncated_paths)?;
    if opts.inputs.crosstalk {
        env.set("crosstalk", &crosstalk)?;
    }
    if let Some(cr) = &check_res {
        env.set("check", &cr.to_summary_json()?)?;
    }

    let rev_str = committed.rev.to_string();
    if !top_paths.is_empty() {
        env.push_next_action(&[
            "ruststa", "path", "-w", ws_arg, "--rev", &rev_str, "--target", "path1", "--format",
            "json",
        ]);
    }
    env.push_next_action(&[
        "ruststa",
        "report",
        "-w",
        ws_arg,
        "--rev",
        &rev_str,
        "--section",
        "endpoints",
        "--filter",
        "setup<0",
        "--format",
        "json",
    ]);

    let exit_code = check_res.map_or(exit::OK, |c| c.exit_code);
    let mut lines = build_run_text_lines(
        "ruststa run",
        committed.rev,
        base.rev(),
        &scope,
        &comp,
        &metrics,
        &top_paths,
        &env.next_actions,
    );

    if opts.inputs.crosstalk {
        let victims = crosstalk.iter().map(|c| c.victims.len()).sum::<usize>();
        lines.push(format!(
            "  crosstalk: {victims} victim nets across analyzed corners (crosstalk.json)"
        ));
    }
    Ok((env, lines, exit_code))
}
