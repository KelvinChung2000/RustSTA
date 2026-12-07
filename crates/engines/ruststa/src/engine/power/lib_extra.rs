// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Supplements the pinned RLIB model with Liberty data that RLIB does not store. Timing
//! constructs and cells unused by the design are skipped without building a syntax tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use rayon::prelude::*;
use rusteda_core::liberty::{Func, Table, Template};
use rusteda_formats::liberty::parse_function;

use crate::engine::input::constr::CornerLibs;
use crate::engine::input::netview::NetlistView;

use super::stream::{Lexer, Token};
use super::{PowerError, PowerLimits};

#[derive(Debug, Default)]
pub(super) struct ExtraLibrary {
    pub name: String,
    pub nom_voltage: Option<f64>,
    pub default_leakage: Option<f64>,
    pub voltage_map: BTreeMap<String, f64>,
    pub power_unit_w: Option<f64>,
    pub cells: BTreeMap<String, ExtraCell>,
    templates: BTreeMap<String, Template>,
}

#[derive(Debug, Default)]
pub(super) struct ExtraCell {
    pub leakage: Vec<Leakage>,
    pub cell_leakage: Option<f64>,
    pub pins: BTreeMap<String, Vec<Internal>>,
}

#[derive(Debug)]
pub(super) struct Leakage {
    pub when: Option<Func>,
    pub rail: Option<String>,
    pub value: f64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Internal {
    pub when: Option<Func>,
    pub rail: Option<String>,
    pub related: Option<String>,
    pub related_output: Option<String>,
    pub rise: Option<Table>,
    pub fall: Option<Table>,
    pub both: Option<Table>,
}

pub(super) fn read_files(
    paths: &[PathBuf],
    corners: &[CornerLibs<'_>],
    netview: &NetlistView<'_>,
    limits: &PowerLimits,
) -> Result<BTreeMap<String, ExtraLibrary>, PowerError> {
    if paths.len() > limits.max_liberty_files {
        return Err(PowerError::Limit("supplemental Liberty file count"));
    }
    let cells: BTreeSet<_> = (0..netview.num_cells())
        .map(|i| netview.cell_name(i as u32))
        .collect();
    let names: BTreeSet<_> = corners
        .iter()
        .flat_map(|corner| corner.libs)
        .map(|lib| lib.name.as_str())
        .collect();
    let parsed: Vec<Result<ExtraLibrary, PowerError>> = paths
        .par_iter()
        .map(|path| {
            let result = (|| {
                let reader = BufReader::new(File::open(path)?);
                read(reader, &cells, limits)
            })();
            let library = result
                .map_err(|error| PowerError::input(format!("{}: {error}", path.display())))?;
            if !names.contains(library.name.as_str()) {
                return Err(PowerError::input(format!(
                    "{}: Liberty library {:?} does not match a selected revision library",
                    path.display(),
                    library.name
                )));
            }
            Ok(library)
        })
        .collect();
    let mut libraries = BTreeMap::new();
    for library in parsed {
        let library = library?;
        let name = library.name.clone();
        if libraries.insert(name.clone(), library).is_some() {
            return Err(PowerError::input(format!(
                "multiple raw Liberty files for library {name:?}"
            )));
        }
    }
    Ok(libraries)
}

pub(crate) enum Item {
    Attribute(String),
    Call(Vec<String>),
    Group(Vec<String>),
}

pub(crate) struct Parser<'a, R> {
    lexer: Lexer<R>,
    limits: &'a PowerLimits,
}

impl<'a, R: BufRead> Parser<'a, R> {
    pub(crate) fn open(reader: R, limits: &'a PowerLimits) -> Result<(Self, String), PowerError> {
        let mut lexer = Lexer::new(
            reader,
            limits.max_liberty_bytes,
            limits.max_token_bytes,
            b"():;{},",
            "Liberty",
        );
        if lexer.word()? != "library" {
            return Err(lexer.error("expected library group"));
        }
        lexer.expect(b'(')?;
        let name = lexer.word()?;
        lexer.expect(b')')?;
        lexer.expect(b'{')?;
        Ok((Self { lexer, limits }, name))
    }

    pub(crate) fn finish(&mut self) -> Result<(), PowerError> {
        if self.lexer.next()?.is_some() {
            return Err(self.lexer.error("trailing data after library group"));
        }
        Ok(())
    }
}

impl<R: BufRead> Parser<'_, R> {
    pub(crate) fn item(&mut self) -> Result<Option<(String, Item)>, PowerError> {
        let key = loop {
            match self.lexer.token()? {
                Token::Punct(b'}') => return Ok(None),
                Token::Punct(b';') => {}
                Token::Text(key) => break key,
                _ => return Err(self.lexer.error("expected Liberty attribute or group")),
            }
        };
        let item = match self.lexer.token()? {
            Token::Punct(b':') => {
                let mut value = String::new();
                loop {
                    match self.lexer.token()? {
                        Token::Punct(b';') => break,
                        Token::Text(part) => {
                            if !value.is_empty() {
                                value.push(' ');
                            }
                            if value.len().saturating_add(part.len()) > self.limits.max_token_bytes
                            {
                                return Err(PowerError::Limit("Liberty attribute length"));
                            }
                            value.push_str(&part);
                        }
                        _ => return Err(self.lexer.error("expected Liberty attribute value")),
                    }
                }
                Item::Attribute(value)
            }
            Token::Punct(b'(') => {
                let mut args = Vec::new();
                loop {
                    match self.lexer.token()? {
                        Token::Punct(b')') => break,
                        Token::Punct(b',') => {}
                        Token::Text(arg) => {
                            if args.len() >= self.limits.max_signal_width {
                                return Err(PowerError::Limit("Liberty argument count"));
                            }
                            args.push(arg);
                        }
                        _ => return Err(self.lexer.error("expected Liberty argument")),
                    }
                }
                match self.lexer.token()? {
                    Token::Punct(b'{') => Item::Group(args),
                    Token::Punct(b';') => Item::Call(args),
                    _ => return Err(self.lexer.error("expected Liberty group body or semicolon")),
                }
            }
            _ => return Err(self.lexer.error("expected ':' or '(' after Liberty name")),
        };
        Ok(Some((key, item)))
    }

    pub(crate) fn skip(&mut self, item: Item, depth: usize) -> Result<(), PowerError> {
        if matches!(item, Item::Group(_)) {
            self.lexer.skip_group(
                b'{',
                b'}',
                self.limits.max_scope_depth.saturating_sub(depth),
            )?;
        }
        Ok(())
    }

    fn check_depth(&self, depth: usize) -> Result<(), PowerError> {
        if depth > self.limits.max_scope_depth {
            return Err(PowerError::Limit("Liberty group depth"));
        }
        Ok(())
    }

    pub(crate) fn number(&self, text: &str) -> Result<f64, PowerError> {
        text.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .ok_or_else(|| self.lexer.error(format!("invalid Liberty number {text:?}")))
    }

    pub(crate) fn numbers(&self, args: &[String]) -> Result<Vec<f64>, PowerError> {
        let mut values = Vec::new();
        for word in args
            .iter()
            .flat_map(|arg| arg.split(|c: char| c == ',' || c.is_ascii_whitespace()))
        {
            if !word.is_empty() {
                if values.len() >= self.limits.max_signal_width {
                    return Err(PowerError::Limit("Liberty table size"));
                }
                values.push(self.number(word)?);
            }
        }
        Ok(values)
    }

    pub(crate) fn when(&self, text: &str) -> Result<Func, PowerError> {
        // The core function parser is recursive. Bound nested/unary operators as well as overall
        // expression length before calling it from an untrusted supplemental file.
        if text.len() > self.limits.max_name_bytes
            || text
                .bytes()
                .filter(|&b| matches!(b, b'(' | b'!' | b'~' | b'\''))
                .count()
                > 256
        {
            return Err(PowerError::Limit("Liberty power expression size"));
        }
        parse_function(text).map_err(|e| {
            self.lexer
                .error(format!("invalid power condition {text:?}: {e}"))
        })
    }

    fn library(&mut self, name: String, used: &BTreeSet<&str>) -> Result<ExtraLibrary, PowerError> {
        self.check_depth(1)?;
        let mut library = ExtraLibrary {
            name,
            ..ExtraLibrary::default()
        };
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("nom_voltage", Item::Attribute(v)) => library.nom_voltage = Some(self.number(&v)?),
                ("default_cell_leakage_power", Item::Attribute(v)) => {
                    library.default_leakage = Some(self.number(&v)?)
                }
                ("power_unit", Item::Attribute(v)) => {
                    library.power_unit_w =
                        Some(power_unit(&v).ok_or_else(|| self.lexer.error("invalid power_unit"))?);
                }
                ("voltage_map", Item::Call(args)) => {
                    let [rail, voltage] = &args[..] else {
                        return Err(self
                            .lexer
                            .error("expected a rail and voltage in voltage_map"));
                    };
                    library
                        .voltage_map
                        .insert(rail.clone(), self.number(voltage)?);
                }
                ("power_lut_template", Item::Group(args)) => {
                    let name = group_name(args)?;
                    library.templates.insert(name, self.template(2)?);
                }
                ("cell", Item::Group(args))
                    if args
                        .first()
                        .is_some_and(|name| used.contains(name.as_str())) =>
                {
                    let name = group_name(args)?;
                    library.cells.insert(name, self.cell(2)?);
                }
                (_, item) => self.skip(item, 1)?,
            }
        }
        for cell in library.cells.values_mut() {
            for pin in cell.pins.values_mut() {
                for arc in pin {
                    for table in [&mut arc.rise, &mut arc.fall, &mut arc.both]
                        .into_iter()
                        .flatten()
                    {
                        resolve_table(table, &library.templates)?;
                    }
                }
            }
        }
        Ok(library)
    }

    fn cell(&mut self, depth: usize) -> Result<ExtraCell, PowerError> {
        self.check_depth(depth)?;
        let mut cell = ExtraCell::default();
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("cell_leakage_power", Item::Attribute(v)) => {
                    cell.cell_leakage = Some(self.number(&v)?)
                }
                ("leakage_power", Item::Group(_)) => cell.leakage.push(self.leakage(depth + 1)?),
                ("pin", Item::Group(args)) => {
                    let arcs = self.pin(depth + 1, &mut cell.pins)?;
                    for name in args {
                        if !arcs.is_empty() {
                            cell.pins
                                .entry(name)
                                .or_default()
                                .extend(arcs.iter().cloned());
                        }
                    }
                }
                ("bus" | "bundle", Item::Group(_)) => {
                    self.pin(depth + 1, &mut cell.pins)?;
                }
                (_, item) => self.skip(item, depth)?,
            }
        }
        Ok(cell)
    }

    fn pin(
        &mut self,
        depth: usize,
        pins: &mut BTreeMap<String, Vec<Internal>>,
    ) -> Result<Vec<Internal>, PowerError> {
        self.check_depth(depth)?;
        let mut arcs = Vec::new();
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("internal_power", Item::Group(_)) => arcs.push(self.internal(depth + 1)?),
                ("pin" | "bus" | "bundle", Item::Group(args)) => {
                    let inner = self.pin(depth + 1, pins)?;
                    for name in args {
                        if !inner.is_empty() {
                            pins.entry(name).or_default().extend(inner.iter().cloned());
                        }
                    }
                }
                (_, item) => self.skip(item, depth)?,
            }
        }
        Ok(arcs)
    }

    fn leakage(&mut self, depth: usize) -> Result<Leakage, PowerError> {
        self.check_depth(depth)?;
        let (mut value, mut when, mut rail) = (None, None, None);
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("when", Item::Attribute(v)) => when = Some(self.when(&v)?),
                ("related_pg_pin", Item::Attribute(v)) => rail = Some(v),
                ("value", Item::Attribute(v)) => value = Some(self.number(&v)?),
                (_, item) => self.skip(item, depth)?,
            }
        }
        let value = value.ok_or_else(|| self.lexer.error("leakage_power has no value"))?;
        Ok(Leakage { when, rail, value })
    }

    fn internal(&mut self, depth: usize) -> Result<Internal, PowerError> {
        self.check_depth(depth)?;
        let mut arc = Internal::default();
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("when", Item::Attribute(v)) => arc.when = Some(self.when(&v)?),
                ("related_pin", Item::Attribute(v)) => arc.related = Some(v),
                ("related_output_pin", Item::Attribute(v)) => arc.related_output = Some(v),
                ("related_pg_pin", Item::Attribute(v)) => arc.rail = Some(v),
                ("rise_power" | "fall_power" | "power", Item::Group(args)) => {
                    let name = group_name(args)?;
                    let table = self.table(name, depth + 1)?;
                    match key.as_str() {
                        "rise_power" => arc.rise = Some(table),
                        "fall_power" => arc.fall = Some(table),
                        _ => arc.both = Some(table),
                    }
                }
                (_, item) => self.skip(item, depth)?,
            }
        }
        Ok(arc)
    }

    fn template(&mut self, depth: usize) -> Result<Template, PowerError> {
        let t = self.table(String::new(), depth)?;
        Ok(Template {
            variable_1: t.variable_1,
            variable_2: t.variable_2,
            variable_3: t.variable_3,
            index_1: t.index_1,
            index_2: t.index_2,
            index_3: t.index_3,
        })
    }

    fn table(&mut self, name: String, depth: usize) -> Result<Table, PowerError> {
        self.check_depth(depth)?;
        let mut table = Table {
            template: name,
            ..Table::default()
        };
        while let Some((key, item)) = self.item()? {
            match (key.as_str(), item) {
                ("variable_1", Item::Attribute(v)) => table.variable_1 = Some(v),
                ("variable_2", Item::Attribute(v)) => table.variable_2 = Some(v),
                ("variable_3", Item::Attribute(v)) => table.variable_3 = Some(v),
                ("index_1", Item::Call(v)) => table.index_1 = self.numbers(&v)?,
                ("index_2", Item::Call(v)) => table.index_2 = self.numbers(&v)?,
                ("index_3", Item::Call(v)) => table.index_3 = self.numbers(&v)?,
                ("values", Item::Call(v)) => table.values = self.numbers(&v)?,
                (_, item) => self.skip(item, depth)?,
            }
        }
        Ok(table)
    }
}

pub(crate) fn group_name(mut args: Vec<String>) -> Result<String, PowerError> {
    if args.len() == 1 {
        Ok(args.pop().expect("group name"))
    } else {
        Err(PowerError::input("expected one Liberty group name"))
    }
}

fn resolve_table(
    table: &mut Table,
    templates: &BTreeMap<String, Template>,
) -> Result<(), PowerError> {
    if let Some(template) = templates.get(&table.template) {
        let scalar = table.values.len() == 1
            && table.index_1.is_empty()
            && table.index_2.is_empty()
            && table.index_3.is_empty();
        for (axis, default, variable, var_default) in [
            (
                &mut table.index_1,
                &template.index_1,
                &mut table.variable_1,
                &template.variable_1,
            ),
            (
                &mut table.index_2,
                &template.index_2,
                &mut table.variable_2,
                &template.variable_2,
            ),
            (
                &mut table.index_3,
                &template.index_3,
                &mut table.variable_3,
                &template.variable_3,
            ),
        ] {
            if axis.is_empty() && !scalar {
                axis.clone_from(default);
            }
            if variable.is_none() {
                variable.clone_from(var_default);
            }
        }
    }
    if table.is_consistent3()
        && [&table.index_1, &table.index_2, &table.index_3]
            .into_iter()
            .all(|index| index.windows(2).all(|pair| pair[0] < pair[1]))
    {
        Ok(())
    } else {
        Err(PowerError::input(format!(
            "malformed Liberty power table {:?}",
            table.template
        )))
    }
}

fn power_unit(text: &str) -> Option<f64> {
    for (unit, scale) in [
        ("MW", 1e6),
        ("kW", 1e3),
        ("mW", 1e-3),
        ("uW", 1e-6),
        ("nW", 1e-9),
        ("pW", 1e-12),
        ("fW", 1e-15),
        ("W", 1.0),
    ] {
        if let Some(magnitude) = text.strip_suffix(unit)
            && let Ok(value) = magnitude.trim().parse::<f64>()
            && value.is_finite()
            && value > 0.0
        {
            return Some(value * scale);
        }
    }
    None
}

fn read(
    reader: impl BufRead,
    used: &BTreeSet<&str>,
    limits: &PowerLimits,
) -> Result<ExtraLibrary, PowerError> {
    let (mut parser, name) = Parser::open(reader, limits)?;
    let library = parser.library(name, used)?;
    parser.finish()?;
    Ok(library)
}
