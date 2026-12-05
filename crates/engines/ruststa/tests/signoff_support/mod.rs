// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

#![allow(dead_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusteda_core::{
    liberty::{Direction, Library},
    netlist::{GateNetlist, PinDir},
};
use rusteda_formats::verilog::netlist::read_structural;

pub fn netlist(text: &str, lib: &Library) -> GateNetlist {
    read_structural(text, "top.v", &|name| {
        let cell = lib.cell(name)?;
        Some(
            cell.pins
                .iter()
                .map(|pin| {
                    let dir = match pin.direction {
                        Direction::Input => PinDir::Input,
                        Direction::Output => PinDir::Output,
                        Direction::Inout => PinDir::Inout,
                        Direction::Internal => PinDir::Other,
                    };
                    (pin.name.clone(), dir)
                })
                .collect(),
        )
    })
    .unwrap()
}

pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../../.work/{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn deck(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

pub fn rustspice() -> Option<PathBuf> {
    let path = std::env::var_os("RUSTSTA_RUSTSPICE").map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../../../.work/target/RustSpice/release/rustspice")
        },
        PathBuf::from,
    );
    if path.is_file() {
        Some(path)
    } else {
        eprintln!("RustSpice differential skipped. Set RUSTSTA_RUSTSPICE.");
        None
    }
}

pub struct Waveform {
    columns: Vec<String>,
    rows: Vec<f64>,
}

impl Waveform {
    fn parse(raw: &[u8]) -> Self {
        let marker = b"Binary:\n";
        let offset = raw.windows(marker.len()).position(|v| v == marker).unwrap();
        let header = std::str::from_utf8(&raw[..offset]).unwrap();
        let cols = header.split_once("Variables:\n").unwrap().1;
        let columns = cols
            .lines()
            .map(|line| line.split_whitespace().nth(1).unwrap().to_string())
            .collect::<Vec<_>>();
        let data = &raw[offset + marker.len()..];
        assert_eq!(data.len() % (columns.len() * 8), 0);
        let rows = data
            .as_chunks::<8>()
            .0
            .iter()
            .map(|p| f64::from_le_bytes(*p))
            .collect();
        Self { columns, rows }
    }

    pub fn crossing(&self, name: &str, trip: f64, sample: &str) -> (f64, f64) {
        let find = |name| self.columns.iter().position(|v| v == name).unwrap();
        let index = find(name);
        let watch = find(sample);
        let mut rows = self.rows.chunks_exact(self.columns.len());
        let mut prev = rows.next().unwrap();
        for row in rows {
            if prev[index] < trip && row[index] >= trip {
                let fraction = (trip - prev[index]) / (row[index] - prev[index]);
                let time = (prev[0] + fraction * (row[0] - prev[0])) * 1e9;
                let voltage = prev[watch] + fraction * (row[watch] - prev[watch]);
                return (time, voltage);
            }
            prev = row;
        }
        panic!("{name} did not rise to {trip} V");
    }
}

pub fn simulate(oracle: &Path, work: &Scratch, name: &str, deck: &str) -> Waveform {
    let deck = work.deck(&format!("{name}.cir"), deck);
    let raw = work.path().join(format!("{name}.raw"));
    let out = Command::new(oracle)
        .args(["run", "--strict", "--max-points", "30000", "--raw"])
        .arg(&raw)
        .arg(deck)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "RustSpice {name}: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Waveform::parse(&fs::read(raw).unwrap())
}
