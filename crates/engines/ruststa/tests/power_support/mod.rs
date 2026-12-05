// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

use rusteda_core::liberty::{Direction, Library};
use rusteda_core::netlist::{FrozenNetlist, PinDir};
use rusteda_formats::verilog::netlist::read_structural;

pub fn frozen(verilog: &str, library: &Library) -> FrozenNetlist<'static> {
    read_structural(verilog, "power.v", &|name| {
        let cell = library.cell(name)?;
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
    .unwrap_or_else(|error| panic!("{error:?}"))
    .freeze()
}
