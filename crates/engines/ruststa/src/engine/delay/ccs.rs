// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Supplementary Liberty current and receiver models for extracted resistive loads.

mod liberty;
mod transient;

pub use liberty::parse_ccs_library;
pub use transient::{CcsPiTiming, Receiver, solve_ccs_pi};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::BufReader,
    sync::Arc,
};

use rusteda_compute::rc::Pi;
use rusteda_core::{diag::Diag, liberty::Func};

use crate::engine::{
    analysis::{AnalysisOptions, ResourceLimits},
    input::{NetlistView, NodeKind, libview::TimingLib},
    types::{An, LibArc, NetRow, Tr},
};

#[derive(Debug, Clone, PartialEq)]
pub struct CcsLibrary {
    pub name: String,
    pub voltage: f64,
    cells: BTreeMap<String, CcsCell>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct CcsCell {
    pins: BTreeMap<String, CcsPin>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct CcsPin {
    arcs: Vec<CcsArc>,
    receiver: ReceiverCaps,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct CcsArc {
    related: String,
    kind: String,
    when: Option<Func>,
    driver: [Option<CurrentTable>; 2],
    receiver: ReceiverCaps,
}

/// Solved CCS waveform of a clock-to-output or combinational driver.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CcsDrive {
    pub pi: Pi,
    pub timing: CcsPiTiming,
}

/// A set of current samples in mA on varying slew and load at the driver output.
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentTable {
    rows: Vec<CurrentRow>,
}

#[derive(Debug, Clone, PartialEq)]
struct CurrentRow {
    slew_ns: f64,
    vectors: Vec<CurrentVector>,
}

#[derive(Debug, Clone, PartialEq)]
struct CurrentVector {
    load_pf: f64,
    times_ns: Vec<f64>,
    current_ma: Vec<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct ReceiverCaps {
    data: [[Option<CapTable>; 2]; 2],
}

#[derive(Debug, Clone, PartialEq)]
struct CapTable {
    slew_ns: Vec<f64>,
    load_pf: Vec<f64>,
    values_pf: Vec<f64>,
}

impl CcsLibrary {
    /// Finds an output current group for the specified Liberty arc and output transition.
    pub fn current(
        &self,
        cell: &str,
        from: &str,
        to: &str,
        timing_type: &str,
        when: Option<&Func>,
        tr: Tr,
    ) -> Option<&CurrentTable> {
        self.cells
            .get(cell)?
            .pins
            .get(to)?
            .arcs
            .iter()
            .find_map(|arc| {
                (arc.related.split_ascii_whitespace().any(|pin| pin == from)
                    && arc.kind == timing_type
                    && arc.when.as_ref() == when)
                    .then(|| arc.driver[tr.index()].as_ref())
                    .flatten()
            })
    }

    /// The pre/post-threshold capacitance of a receiving pin at the given slew and load.
    pub fn receiver_capacitance(
        &self,
        cell: &str,
        pin: &str,
        tr: Tr,
        slew_ns: f64,
        load_pf: f64,
    ) -> [Option<f64>; 2] {
        let Some(pin) = self.cells.get(cell).and_then(|cell| cell.pins.get(pin)) else {
            return [None; 2];
        };
        // At a pin with several state-dependent receiver tables, retain the largest load.
        std::array::from_fn(|i| {
            std::iter::once(&pin.receiver)
                .chain(pin.arcs.iter().map(|arc| &arc.receiver))
                .filter_map(|r| r.data[tr.index()][i].as_ref())
                .map(|table| table.eval(slew_ns, load_pf))
                .reduce(f64::max)
        })
    }

    pub fn has_current_tables(&self) -> bool {
        self.cells
            .values()
            .flat_map(|cell| cell.pins.values())
            .flat_map(|pin| &pin.arcs)
            .any(|arc| arc.driver.iter().any(Option::is_some))
    }
}

fn bracket<T>(axis: &[T], value: f64, at: impl Fn(&T) -> f64) -> (usize, usize, f64) {
    let edge = axis.partition_point(|v| at(v) < value);
    if edge == 0 {
        return (0, 0, 0.0);
    }
    if edge == axis.len() {
        return (edge - 1, edge - 1, 0.0);
    }
    let low = at(&axis[edge - 1]);
    let high = at(&axis[edge]);
    (edge - 1, edge, (value - low) / (high - low))
}

fn lerp(a: f64, b: f64, f: f64) -> f64 {
    a + (b - a) * f
}

impl CapTable {
    fn eval(&self, slew: f64, load: f64) -> f64 {
        let (a, b, sf) = bracket(&self.slew_ns, slew, |&x| x);
        let (c, d, cf) = bracket(&self.load_pf, load, |&x| x);
        let row = |index| {
            lerp(
                self.values_pf[index * self.load_pf.len() + c],
                self.values_pf[index * self.load_pf.len() + d],
                cf,
            )
        };
        lerp(row(a), row(b), sf)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CcsModels {
    pub libs: Vec<Arc<CcsLibrary>>,
    pub limits: ResourceLimits,
}

pub(crate) fn attach_libraries(
    libs: &mut [TimingLib],
    options: &AnalysisOptions,
) -> Result<(), Diag> {
    let source_paths = |corner: &str| {
        options
            .ccs_corner_libs
            .get(corner)
            .unwrap_or(&options.ccs_libs)
    };
    let paths: BTreeSet<_> = libs
        .iter()
        .flat_map(|lib| source_paths(&lib.corner))
        .collect();
    if paths.len() > 64 {
        return Err(error("too many supplemental CCS Liberty files"));
    }
    let byte_limit = options
        .resources
        .max_ccs_lib_bytes
        .min(options.max_state_bytes / 2);
    let mut total_bytes = 0u64;
    let mut raw = BTreeMap::new();
    for path in paths {
        let open = |e: std::io::Error| error(format!("{}: {e}", path.display()));
        let file = File::open(path).map_err(open)?;
        let bytes = file.metadata().map_err(open)?.len();
        total_bytes = total_bytes.saturating_add(bytes);
        if total_bytes > byte_limit {
            return Err(error("aggregate CCS Liberty input byte budget exceeded"));
        }
        let lib = parse_ccs_library(BufReader::new(file), &options.resources)
            .map_err(|e| error(format!("{}: {}", path.display(), e.message)))?;
        raw.insert(path, Arc::new(lib));
    }
    for lib in libs {
        let sources: Vec<_> = source_paths(&lib.corner)
            .iter()
            .map(|path| Arc::clone(&raw[path]))
            .collect();
        lib.attach_ccs(&sources, &options.resources)?;
    }
    Ok(())
}

pub(crate) fn error(message: impl Into<String>) -> Diag {
    Diag::error("T0083", message)
}

impl TimingLib {
    fn attach_ccs(
        &mut self,
        sources: &[Arc<CcsLibrary>],
        limits: &ResourceLimits,
    ) -> Result<(), Diag> {
        let names: BTreeSet<_> = self.cells.iter().map(|c| c.library.as_str()).collect();
        let mut libs = Vec::new();
        for src in sources
            .iter()
            .filter(|src| names.contains(src.name.as_str()))
        {
            if let Some(other) = libs
                .iter()
                .find(|other: &&Arc<CcsLibrary>| other.name == src.name)
            {
                if other != src {
                    return Err(error(format!(
                        "ambiguous CCS sources for library '{}'",
                        src.name
                    )));
                }
            } else {
                libs.push(Arc::clone(src));
            }
        }
        if !libs.is_empty() {
            self.ccs = Some(Arc::new(CcsModels {
                libs,
                limits: limits.clone(),
            }));
        }
        Ok(())
    }

    pub fn has_ccs(&self) -> bool {
        self.ccs
            .as_ref()
            .is_some_and(|models| models.libs.iter().any(|lib| lib.has_current_tables()))
    }

    pub(crate) fn ccs_pi(
        &self,
        arc: LibArc,
        tr: Tr,
        slew: f64,
        pi: Pi,
        network: Option<(&NetlistView<'_>, NetRow, An)>,
    ) -> Result<Option<CcsPiTiming>, Diag> {
        let Some(models) = &self.ccs else {
            return Ok(None);
        };
        if pi.resistance <= 0.0 || pi.far <= 0.0 {
            return Ok(None);
        }
        let pa = self.arc(arc);
        let cell = &self.cells[pa.cell];
        let Some(lib) = models.libs.iter().find(|lib| lib.name == cell.library) else {
            return Ok(None);
        };
        let Some(current) = lib.current(
            &cell.name,
            &cell.pins[pa.from].name,
            &cell.pins[pa.to].name,
            &pa.timing_type,
            pa.when.as_ref(),
            tr,
        ) else {
            return Ok(None);
        };
        let mut receiver = Vec::new();
        if let Some((view, net, an)) = network {
            for &pin in view.loads(net) {
                let NodeKind::InstancePin { cell, cell_pin, .. } = view.node_kind(pin) else {
                    continue;
                };
                let pin_row = view.cell_pin_name(cell, cell_pin);
                let Some(cell) = self.cell(view.cell_name(cell)) else {
                    continue;
                };
                let Some(pin_index) = cell.pin(pin_row) else {
                    continue;
                };
                if let Some(raw) = models.libs.iter().find(|lib| lib.name == cell.library)
                    && let Some(ccs_pin) =
                        raw.cells.get(&cell.name).and_then(|c| c.pins.get(pin_row))
                    && std::iter::once(&ccs_pin.receiver)
                        .chain(ccs_pin.arcs.iter().map(|a| &a.receiver))
                        .any(|r| r.data[tr.index()].iter().any(Option::is_some))
                {
                    receiver.push((
                        raw.as_ref(),
                        cell.name.as_str(),
                        pin_row,
                        cell.pins[pin_index].cap[tr.index()][an.index()],
                    ));
                }
            }
        }
        let thresholds = cell.thresholds.rc(tr == Tr::Fall);
        transient::solve_with_receiver(
            current,
            slew,
            pi,
            lib.voltage,
            thresholds,
            &models.limits,
            |receiver_slew, load| {
                let mut adjusted = [pi.far; 2];
                for (raw, cell, pin, base) in &receiver {
                    for (dst, cap) in adjusted.iter_mut().zip(raw.receiver_capacitance(
                        cell,
                        pin,
                        tr,
                        receiver_slew,
                        load,
                    )) {
                        *dst += cap.map_or(0.0, |cap| cap - base);
                    }
                }
                Receiver {
                    pre_pf: adjusted[0].max(0.0),
                    post_pf: adjusted[1].max(0.0),
                }
            },
        )
        .map(Some)
    }
}
