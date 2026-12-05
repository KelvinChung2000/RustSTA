// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

use std::{collections::BTreeMap, io::BufRead};

use rusteda_core::diag::Diag;

use super::{
    CapTable, CcsArc, CcsCell, CcsLibrary, CcsPin, CurrentRow, CurrentTable, CurrentVector,
    ReceiverCaps, error,
};
use crate::engine::{
    analysis::ResourceLimits,
    power::{
        PowerLimits,
        lib_extra::{Item, Parser, group_name},
    },
    types::Tr,
};

/// Reads only CCS data from a Liberty stream, sharing the bounded Liberty tokenizer
/// used by the power reader. The pinned RLIB timing model is left intact.
pub fn parse_ccs_library(
    reader: impl BufRead,
    limits: &ResourceLimits,
) -> Result<CcsLibrary, Diag> {
    let parse_limits = PowerLimits {
        max_liberty_bytes: limits.max_ccs_lib_bytes,
        max_signal_width: limits.max_ccs_samples.min(1 << 16),
        ..PowerLimits::default()
    };
    let (parser, name) = Parser::open(reader, &parse_limits).map_err(parse_error)?;
    let mut parse = CcsParser {
        parser,
        limits,
        templates: BTreeMap::new(),
        vectors: 0,
        samples: 0,
    };
    parse.library(name)
}

fn parse_error(e: crate::engine::power::PowerError) -> Diag {
    error(e.to_string())
}

#[derive(Default)]
struct Axes {
    index: [Vec<f64>; 3],
    variable: [String; 3],
}

#[derive(Default)]
struct Table {
    axes: Axes,
    values: Vec<f64>,
    reference: f64,
}

struct CcsParser<'l, R> {
    parser: Parser<'l, R>,
    limits: &'l ResourceLimits,
    templates: BTreeMap<String, Axes>,
    vectors: usize,
    samples: usize,
}

impl<R: BufRead> CcsParser<'_, R> {
    fn item(&mut self) -> Result<Option<(String, Item)>, Diag> {
        self.parser.item().map_err(parse_error)
    }

    fn skip(&mut self, item: Item, depth: usize) -> Result<(), Diag> {
        self.parser.skip(item, depth).map_err(parse_error)
    }

    fn library(&mut self, name: String) -> Result<CcsLibrary, Diag> {
        let mut out = CcsLibrary {
            name,
            voltage: 1.0,
            cells: BTreeMap::new(),
        };
        let (mut time, mut capacitance, mut current) = (1.0, 1.0, 1.0);
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("time_unit", Item::Attribute(s)) => {
                    time = unit(
                        &s,
                        &[
                            ("ns", 1.0),
                            ("ps", 1e-3),
                            ("fs", 1e-6),
                            ("us", 1e3),
                            ("s", 1e9),
                        ],
                    )?
                }
                ("current_unit", Item::Attribute(s)) => {
                    current = unit(
                        &s,
                        &[
                            ("ma", 1.0),
                            ("ua", 1e-3),
                            ("na", 1e-6),
                            ("pa", 1e-9),
                            ("a", 1e3),
                        ],
                    )?
                }
                ("capacitive_load_unit", Item::Call(args)) => {
                    capacitance = unit(
                        &args.join(""),
                        &[("pf", 1.0), ("ff", 1e-3), ("af", 1e-6), ("nf", 1e3)],
                    )?;
                }
                ("nom_voltage", Item::Attribute(s)) => {
                    out.voltage = self.parser.number(&s).map_err(parse_error)?;
                }
                (
                    "output_current_template"
                    | "lu_table_template"
                    | "receiver_capacitance_template",
                    Item::Group(args),
                ) => {
                    let name = group_name(args).map_err(parse_error)?;
                    let table = self.table(2)?;
                    self.templates.insert(name, table.axes);
                    if self.templates.len() > self.limits.max_ccs_vectors {
                        return Err(error("CCS template budget exceeded"));
                    }
                }
                ("cell", Item::Group(args)) => {
                    let name = group_name(args).map_err(parse_error)?;
                    let cell = self.cell()?;
                    if !cell.pins.is_empty() && out.cells.insert(name, cell).is_some() {
                        return Err(error("duplicate CCS cell"));
                    }
                }
                (_, item) => self.skip(item, 1)?,
            }
        }
        self.parser.finish().map_err(parse_error)?;
        if out.voltage <= 0.0 || !out.voltage.is_finite() {
            return Err(error("CCS nominal voltage must be finite and positive"));
        }
        for pin in out
            .cells
            .values_mut()
            .flat_map(|cell| cell.pins.values_mut())
        {
            self.scale_receiver(&mut pin.receiver, time, capacitance)?;
            for arc in &mut pin.arcs {
                self.scale_receiver(&mut arc.receiver, time, capacitance)?;
                for wave in arc.driver.iter_mut().flatten() {
                    for row in &mut wave.rows {
                        row.slew_ns *= time;
                        for vector in &mut row.vectors {
                            vector.load_pf *= capacitance;
                            for t in &mut vector.times_ns {
                                *t *= time;
                            }
                            for i in &mut vector.current_ma {
                                *i *= current;
                            }
                            if !row.slew_ns.is_finite()
                                || !vector.load_pf.is_finite()
                                || !vector
                                    .times_ns
                                    .iter()
                                    .chain(&vector.current_ma)
                                    .all(|x| x.is_finite())
                            {
                                return Err(error("CCS waveform unit conversion overflow"));
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    fn cell(&mut self) -> Result<CcsCell, Diag> {
        let mut cell = CcsCell::default();
        while let Some((key, item)) = self.item()? {
            if let ("pin", Item::Group(args)) = (key.as_str(), &item) {
                let name = args
                    .first()
                    .ok_or_else(|| error("unnamed CCS pin"))?
                    .clone();
                let pin = self.pin()?;
                if !pin.arcs.is_empty() || pin.receiver.data.iter().flatten().any(Option::is_some) {
                    cell.pins.insert(name, pin);
                }
            } else {
                self.skip(item, 2)?;
            }
        }
        Ok(cell)
    }

    fn pin(&mut self) -> Result<CcsPin, Diag> {
        let mut pin = CcsPin::default();
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("timing", Item::Group(_)) => {
                    let arc = self.arc()?;
                    if arc.driver.iter().any(Option::is_some)
                        || arc.receiver.data.iter().flatten().any(Option::is_some)
                    {
                        pin.arcs.push(arc);
                    }
                }
                ("receiver_capacitance", Item::Group(_)) => self.receiver(&mut pin.receiver, 4)?,
                (key, item) => self.receiver_item(key, item, &mut pin.receiver, 3)?,
            }
        }
        Ok(pin)
    }

    fn arc(&mut self) -> Result<CcsArc, Diag> {
        let mut when = None;
        let mut arc = CcsArc {
            kind: "combinational".into(),
            ..CcsArc::default()
        };
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("related_pin", Item::Attribute(v)) => arc.related = v,
                ("timing_type", Item::Attribute(v)) => arc.kind = v,
                ("when", Item::Attribute(v)) => when = Some(v),
                ("output_current_rise" | "output_current_fall", Item::Group(args)) => {
                    let tr = if key.ends_with("rise") {
                        Tr::Rise
                    } else {
                        Tr::Fall
                    };
                    let template = args.first().map_or("", String::as_str);
                    arc.driver[tr.index()] = Some(self.current_group(template, tr)?);
                }
                ("receiver_capacitance", Item::Group(_)) => self.receiver(&mut arc.receiver, 5)?,
                (key, item) => self.receiver_item(key, item, &mut arc.receiver, 4)?,
            }
        }
        if arc.driver.iter().any(Option::is_some) {
            if arc.related.is_empty() {
                return Err(error("CCS timing group has no related_pin"));
            }
            arc.when = when
                .as_deref()
                .map(|cond| self.parser.when(cond))
                .transpose()
                .map_err(parse_error)?;
        }
        Ok(arc)
    }

    fn receiver(&mut self, out: &mut ReceiverCaps, depth: usize) -> Result<(), Diag> {
        while let Some((key, item)) = self.item()? {
            self.receiver_item(&key, item, out, depth)?;
        }
        Ok(())
    }

    fn receiver_item(
        &mut self,
        key: &str,
        item: Item,
        out: &mut ReceiverCaps,
        depth: usize,
    ) -> Result<(), Diag> {
        let (tr, part) = match key {
            "receiver_capacitance1_rise" => (Tr::Rise, 0),
            "receiver_capacitance2_rise" => (Tr::Rise, 1),
            "receiver_capacitance1_fall" => (Tr::Fall, 0),
            "receiver_capacitance2_fall" => (Tr::Fall, 1),
            _ => return self.skip(item, depth),
        };
        let (template, mut table) = match item {
            Item::Group(args) => (args.into_iter().next(), self.table(depth + 1)?),
            Item::Attribute(v) => (
                None,
                Table {
                    values: vec![self.parser.number(&v).map_err(parse_error)?],
                    ..Table::default()
                },
            ),
            _ => return Err(error("invalid CCS receiver capacitance table")),
        };
        self.charge_vector()?;
        self.resolve_axes(&mut table.axes, template.as_deref().unwrap_or(""))?;
        if !table.axes.index[2].is_empty() {
            return Err(error("CCS receiver capacitance supports at most two axes"));
        }
        for axis in &mut table.axes.index[..2] {
            if axis.is_empty() {
                axis.push(0.0);
            }
            validate_axis(axis, true)?;
        }
        let [mut slew, mut load, _] = table.axes.index;
        if slew.len().saturating_mul(load.len()) != table.values.len()
            || table.values.iter().any(|&v| v < 0.0)
        {
            return Err(error(
                "invalid CCS receiver capacitance dimensions or values",
            ));
        }
        let mut values = table.values;
        if is_load(&table.axes.variable[0]) || is_slew(&table.axes.variable[1]) {
            let (n, m) = (slew.len(), load.len());
            values = (0..m)
                .flat_map(|j| {
                    (0..n).map({
                        let values = &values;
                        move |i| values[i * m + j]
                    })
                })
                .collect();
            std::mem::swap(&mut slew, &mut load);
        }
        out.data[tr.index()][part] = Some(CapTable {
            slew_ns: slew,
            load_pf: load,
            values_pf: values,
        });
        Ok(())
    }

    fn scale_receiver(&self, receiver: &mut ReceiverCaps, time: f64, cap: f64) -> Result<(), Diag> {
        for table in receiver.data.iter_mut().flatten().flatten() {
            for s in &mut table.slew_ns {
                *s *= time;
            }
            for c in table.load_pf.iter_mut().chain(&mut table.values_pf) {
                *c *= cap;
            }
            if !table
                .slew_ns
                .iter()
                .chain(&table.load_pf)
                .chain(&table.values_pf)
                .all(|x| x.is_finite())
            {
                return Err(error("CCS receiver capacitance unit conversion overflow"));
            }
        }
        Ok(())
    }

    fn current_group(&mut self, parent: &str, tr: Tr) -> Result<CurrentTable, Diag> {
        let mut vectors = Vec::new();
        while let Some((key, item)) = self.item()? {
            if let ("vector", Item::Group(args)) = (key.as_str(), &item) {
                self.charge_vector()?;
                let mut table = self.table(6)?;
                self.resolve_axes(&mut table.axes, args.first().map_or(parent, String::as_str))?;
                let si = table
                    .axes
                    .variable
                    .iter()
                    .position(|v| is_slew(v))
                    .unwrap_or(0);
                let li = table
                    .axes
                    .variable
                    .iter()
                    .position(|v| is_load(v))
                    .unwrap_or(1);
                let ti = table
                    .axes
                    .variable
                    .iter()
                    .position(|v| v == "time")
                    .unwrap_or(2);
                if si == li || si == ti || li == ti {
                    return Err(error("invalid CCS output current template axes"));
                }
                let [slew] = table.axes.index[si].as_slice() else {
                    return Err(error("CCS vector requires one input slew"));
                };
                let [load] = table.axes.index[li].as_slice() else {
                    return Err(error("CCS vector requires one load"));
                };
                if *slew < 0.0 || *load < 0.0 {
                    return Err(error("negative CCS slew or load index"));
                }
                let (slew, load) = (*slew, *load);
                let mut times = std::mem::take(&mut table.axes.index[ti]);
                if times.len() < 2 || times.len() != table.values.len() {
                    return Err(error(
                        "CCS time and current vectors have different dimensions",
                    ));
                }
                for t in &mut times {
                    *t -= table.reference;
                }
                validate_axis(&times, false)?;
                let flip = tr == Tr::Fall && table.values.iter().sum::<f64>() < 0.0;
                let currents = if flip {
                    table.values.into_iter().map(|i| -i).collect()
                } else {
                    table.values
                };
                vectors.push((
                    slew,
                    CurrentVector {
                        load_pf: load,
                        times_ns: times,
                        current_ma: currents,
                    },
                ));
            } else {
                self.skip(item, 5)?;
            }
        }
        vectors.sort_by(|(a, av), (b, bv)| {
            a.total_cmp(b)
                .then_with(|| av.load_pf.total_cmp(&bv.load_pf))
        });
        let mut rows: Vec<CurrentRow> = Vec::new();
        for (slew, vector) in vectors {
            if let Some(row) = rows.last_mut()
                && row.slew_ns == slew
            {
                if row
                    .vectors
                    .last()
                    .is_some_and(|v| v.load_pf == vector.load_pf)
                {
                    return Err(error("duplicate CCS input slew and load vector"));
                }
                row.vectors.push(vector);
            } else {
                rows.push(CurrentRow {
                    slew_ns: slew,
                    vectors: vec![vector],
                });
            }
        }
        if rows.is_empty() {
            return Err(error("empty CCS output current group"));
        }
        Ok(CurrentTable { rows })
    }

    fn charge_vector(&mut self) -> Result<(), Diag> {
        self.vectors += 1;
        if self.vectors > self.limits.max_ccs_vectors {
            return Err(error("CCS vector count budget exceeded"));
        }
        Ok(())
    }

    fn resolve_axes(&mut self, local: &mut Axes, name: &str) -> Result<(), Diag> {
        if let Some(template) = self.templates.get(name) {
            for i in 0..3 {
                if local.index[i].is_empty() {
                    self.samples = self.samples.saturating_add(template.index[i].len());
                    if self.samples > self.limits.max_ccs_samples {
                        return Err(error("CCS inherited sample count budget exceeded"));
                    }
                    local.index[i].clone_from(&template.index[i]);
                }
                if local.variable[i].is_empty() {
                    local.variable[i].clone_from(&template.variable[i]);
                }
            }
        }
        Ok(())
    }

    fn table(&mut self, depth: usize) -> Result<Table, Diag> {
        let mut table = Table::default();
        while let Some((key, item)) = self.item()? {
            let slot = key
                .as_bytes()
                .last()
                .and_then(|b| b.checked_sub(b'1'))
                .filter(|&i| i < 3)
                .map(usize::from);
            match (key.as_str(), item, slot) {
                ("reference_time", Item::Attribute(v), _) => {
                    table.reference = self.parser.number(&v).map_err(parse_error)?
                }
                ("values", Item::Call(v), _) => table.values = self.numbers(&v)?,
                ("index_1" | "index_2" | "index_3", Item::Call(v), Some(i)) => {
                    table.axes.index[i] = self.numbers(&v)?
                }
                ("variable_1" | "variable_2" | "variable_3", Item::Attribute(v), Some(i)) => {
                    table.axes.variable[i] = v
                }
                (_, item, _) => self.skip(item, depth)?,
            }
        }
        Ok(table)
    }

    fn numbers(&mut self, args: &[String]) -> Result<Vec<f64>, Diag> {
        let values = self.parser.numbers(args).map_err(parse_error)?;
        self.samples = self.samples.saturating_add(values.len());
        if self.samples > self.limits.max_ccs_samples {
            return Err(error("CCS sample count budget exceeded"));
        }
        Ok(values)
    }
}

fn is_slew(v: &str) -> bool {
    matches!(
        v,
        "input_net_transition" | "input_transition_time" | "related_pin_transition"
    )
}

fn is_load(v: &str) -> bool {
    matches!(v, "total_output_net_capacitance" | "output_net_capacitance")
}

fn validate_axis(axis: &[f64], nonnegative: bool) -> Result<(), Diag> {
    if !axis
        .iter()
        .all(|v| v.is_finite() && (!nonnegative || *v >= 0.0))
        || axis.windows(2).any(|p| p[0] >= p[1])
    {
        return Err(error("CCS index must be finite and strictly increasing"));
    }
    Ok(())
}

fn unit(s: &str, choices: &[(&str, f64)]) -> Result<f64, Diag> {
    let lowered = s.trim().to_ascii_lowercase();
    for &(suffix, factor) in choices {
        if let Some(number) = lowered.strip_suffix(suffix)
            && let Ok(v) = number.trim().parse::<f64>()
            && (v * factor).is_finite()
            && v > 0.0
        {
            return Ok(v * factor);
        }
    }
    Err(error(format!("invalid CCS Liberty unit '{s}'")))
}
