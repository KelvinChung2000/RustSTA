// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

mod common;

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use rusteda_core::netlist::{Conn, GateNetlist, PinDir, PortDir};
use rusteda_workspace::{Invocation, JsonMap, Upstream, Workspace};
use ruststa::engine::power::{PowerLimits, rbin};
use serde_json::Value;

const LIB: &str = include_str!("../../../../verification/fixtures/power/tiny.lib");
const VERILOG: &str = r"
module top(input clk, a, output y);
wire q;
FF ff (.CK(clk), .D(a), .Q(q));
BUF buf0 (.A(q), .Y(y));
endmodule";
const SDC: &str = "create_clock -period 20 [get_ports clk]\nset_load 0.02 [get_ports y]\n";

fn run(ws: &Path, args: &[&str]) -> (ExitCode, String, String) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = ruststa_cli::run_with_io(
        ["ruststa", "power", "-w", ws.to_str().unwrap()]
            .into_iter()
            .chain(args.iter().copied()),
        &mut stdout,
        &mut stderr,
    );
    (
        code,
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

fn add_hierarchical_revision(workspace: &Workspace) {
    let mut netlist = GateNetlist::new("top").unwrap();
    let ff = netlist
        .add_cell_type(
            "FF",
            &[
                ("CK", PinDir::Input),
                ("D", PinDir::Input),
                ("Q", PinDir::Output),
            ],
        )
        .unwrap();
    let buf = netlist
        .add_cell_type("BUF", &[("A", PinDir::Input), ("Y", PinDir::Output)])
        .unwrap();
    netlist.add_port("clk", PortDir::Input, None).unwrap();
    netlist.add_port("a", PortDir::Input, None).unwrap();
    netlist.add_port("y", PortDir::Output, None).unwrap();
    netlist.add_net(Some("q"), None).unwrap();
    let ff = netlist.add_instance("lane/ff", ff).unwrap();
    let buf = netlist.add_instance("lane/buf", buf).unwrap();
    for (instance, pin, net) in [
        (ff, "CK", "clk"),
        (ff, "D", "a"),
        (ff, "Q", "q"),
        (buf, "A", "q"),
        (buf, "Y", "y"),
    ] {
        netlist
            .connect(
                instance,
                pin,
                Conn::Net(netlist.find_net(net, None).unwrap()),
            )
            .unwrap();
    }
    let invocation = Invocation::new("test", "1.0", "test fixture", vec!["test"]);
    let mut txn = workspace
        .begin(workspace.resolve_base("rev1").unwrap(), &invocation)
        .unwrap();
    rusteda_workspace::netlist::add_to_txn(&mut txn, &netlist.freeze(), Upstream::new()).unwrap();
    txn.commit(JsonMap::new()).unwrap();
}

#[test]
fn report_selected_and_all_corners_and_export_full_power_table() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target")
        .join(format!("power-cli-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let workspace = common::corners_workspace(
        &dir,
        &[("tt", LIB, "tiny.lib"), ("ss", LIB, "slow.lib")],
        VERILOG,
        SDC,
    );
    add_hierarchical_revision(&workspace);
    let path = dir.join("ws");
    let rbin_path = dir.join("power.rbin");
    let (code, json, _) = run(
        &path,
        &[
            "--format",
            "json",
            "--hierarchy",
            "--top-instances",
            "1",
            "--out-rbin",
            rbin_path.to_str().unwrap(),
        ],
    );
    assert_eq!(code, ExitCode::SUCCESS, "{json}");
    let payload: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(payload["schema"], "rusteda.v1");
    assert_eq!(payload["activity_source"], "vectorless");
    assert_eq!(payload["corners"][0]["corner"], "tt");
    assert_eq!(payload["corners"][1]["corner"], "ss");
    for corner in payload["corners"].as_array().unwrap() {
        assert_eq!(corner["instances"].as_array().unwrap().len(), 1);
        assert!(corner["total_power_w"].as_f64().unwrap() > 0.0);
        assert_eq!(corner["hierarchy"][0]["name"], "lane");
        assert_eq!(corner["hierarchy"][0]["instance_count"], 2);
    }
    let table = rbin::read(&fs::read(rbin_path).unwrap(), &PowerLimits::default()).unwrap();
    assert_eq!(table.corners.len(), 2);
    assert_eq!(table.corners[0].corner, "ss");
    assert_eq!(table.corners[0].instances.len(), 2);
    let (code, json, _) = run(
        &path,
        &[
            "--format",
            "json",
            "--corner",
            "tt",
            "--rev",
            "rev1",
            "--pin-activity",
            "clk,0,0.5",
            "--net-activity",
            "q,0,0.25",
        ],
    );
    assert_eq!(code, ExitCode::SUCCESS, "{json}");
    let single: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(single["corner"], "tt");
    assert_eq!(single["total_internal_w"], 0.0);
    assert_eq!(single["total_switching_w"], 0.0);
    assert!(single["wall_ms"].as_f64().unwrap() >= 0.0);
    let (code, text, _) = run(&path, &["--corner", "tt", "--top-instances", "2"]);
    assert_eq!(code, ExitCode::SUCCESS);
    assert!(
        text.contains("Sequential") && text.contains("Switching (W)") && text.contains("lane/ff")
    );
    assert_eq!(workspace.resolve_query("HEAD").unwrap().to_string(), "rev2");

    let saif = dir.join("constant.saif");
    let lib = dir.join("tiny.lib");
    fs::write(&lib, LIB).unwrap();
    fs::write(&saif, "(SAIFILE (TIMESCALE 1 ns) (DURATION 20) (INSTANCE top (NET (clk (T0 20) (TC 0)) (a (T0 20) (TC 0)) (q (T1 20) (TC 0)) (y (T1 20) (TC 0)))))").unwrap();
    let (code, json, _) = run(
        &path,
        &[
            "--format",
            "json",
            "--corner",
            "tt",
            "--saif",
            saif.to_str().unwrap(),
            "--lib",
            lib.to_str().unwrap(),
        ],
    );
    assert_eq!(code, ExitCode::SUCCESS, "{json}");
    let measured: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(measured["activity_source"], "saif");
    assert_eq!(measured["annotated_nets"], 4);
    assert_eq!(measured["total_switching_w"], 0.0);
    assert!((measured["total_leakage_w"].as_f64().unwrap() - 35e-9).abs() < 1e-20);

    let (code, json, _) = run(&path, &["--format", "json", "--vcd", "x", "--saif", "y"]);
    assert_ne!(code, ExitCode::SUCCESS);
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap()["command"],
        "ruststa power"
    );
    fs::remove_dir_all(dir).unwrap();
}
