// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Streaming VCD activity. Memory depends on signal declarations and the longest allowed line,
//! independent of the number of timestamps and changes.

use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;

use rustc_hash::FxHashMap;
use rusteda_core::names::escape_segment;

use super::stream::{Lines, signal_name, time_scale};
use super::{Activity, NetRow, PowerError, PowerLimits};

/// Measurement interval in VCD timestamp ticks. The default covers the entire dump from tick zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start: u64,
    pub end: Option<u64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Level {
    Zero,
    One,
    #[default]
    Unknown,
}

impl Level {
    fn parse(value: u8) -> Option<Self> {
        match value {
            b'0' => Some(Self::Zero),
            b'1' => Some(Self::One),
            b'x' | b'X' | b'z' | b'Z' => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct Measure {
    level: Level,
    at: u64,
    high: u64,
    rises: u64,
    falls: u64,
}

impl Measure {
    fn high_until(&self, at: u64, window: Window) -> u64 {
        if self.level == Level::One {
            at.min(window.end.unwrap_or(at))
                .saturating_sub(self.at.max(window.start))
        } else {
            0
        }
    }

    fn change(&mut self, level: Level, at: u64, window: Window) {
        self.high += self.high_until(at, window);
        if at >= window.start && at <= window.end.unwrap_or(at) {
            match (self.level, level) {
                (Level::Zero, Level::One) => self.rises += 1,
                (Level::One, Level::Zero) => self.falls += 1,
                _ => {}
            }
        }
        self.level = level;
        self.at = at;
    }

    fn activity(&self, end: u64, window: Window, seconds: f64) -> Activity {
        Activity {
            duty: (self.high + self.high_until(end, window)) as f64 / (end - window.start) as f64,
            rise_hz: self.rises as f64 / seconds,
            fall_hz: self.falls as f64 / seconds,
        }
    }
}

#[derive(Debug)]
struct Binding {
    width: usize,
    digital: bool,
    bits: Vec<(usize, usize)>,
}

struct Parser<'a, F> {
    scope: Option<&'a str>,
    window: Window,
    limits: &'a PowerLimits,
    resolve: F,
    path: String,
    scope_offsets: Vec<usize>,
    declarations: usize,
    declared_bits: usize,
    definitions_done: bool,
    timescale: Option<f64>,
    at: u64,
    directive: Option<String>,
    args: Vec<String>,
    dump_block: bool,
    vector: Vec<u8>,
    discard_value_id: bool,
    ids: HashMap<String, Binding>,
    net_indices: FxHashMap<NetRow, usize>,
    measurements: Vec<(NetRow, Measure)>,
}

impl<F: FnMut(&str) -> Option<NetRow>> Parser<'_, F> {
    fn directive(&mut self, name: &str) -> Result<(), PowerError> {
        let malformed = || PowerError::input(format!("malformed VCD ${name}"));
        match (name, self.args.as_slice()) {
            ("timescale", args) if self.timescale.is_none() => {
                self.timescale = Some(time_scale(args)?);
            }
            ("scope", [_, name]) if !name.is_empty() => {
                if self.scope_offsets.len() >= self.limits.max_scope_depth {
                    return Err(PowerError::Limit("VCD scope depth"));
                }
                self.declarations += 1;
                if self.declarations > self.limits.max_signals {
                    return Err(PowerError::Limit("VCD declarations"));
                }
                let name = escape_segment(signal_name(name));
                if self.path.len().saturating_add(name.len() + 1) > self.limits.max_name_bytes {
                    return Err(PowerError::Limit("VCD signal name length"));
                }
                self.scope_offsets.push(self.path.len());
                if !self.path.is_empty() {
                    self.path.push('/');
                }
                self.path.push_str(&name);
            }
            ("upscope", []) => {
                let offset = self.scope_offsets.pop().ok_or_else(malformed)?;
                self.path.truncate(offset);
            }
            ("var", _) => self.bind()?,
            ("enddefinitions", []) if self.scope_offsets.is_empty() && self.timescale.is_some() => {
                self.definitions_done = true;
            }
            ("scope" | "upscope" | "timescale" | "enddefinitions", _) => return Err(malformed()),
            _ => {}
        }
        Ok(())
    }

    fn bind(&mut self) -> Result<(), PowerError> {
        let malformed = || PowerError::input("malformed VCD $var declaration");
        let [kind, width, id, reference, tail @ ..] = self.args.as_slice() else {
            return Err(malformed());
        };
        let width: usize = width.parse().map_err(|_| malformed())?;
        if width == 0 {
            return Err(malformed());
        }
        if width > self.limits.max_signal_width.min(i32::MAX as usize) {
            return Err(PowerError::Limit("VCD signal width"));
        }
        self.declarations += 1;
        self.declared_bits = self.declared_bits.saturating_add(width);
        if self.declarations > self.limits.max_signals
            || self.declared_bits > self.limits.max_signals
        {
            return Err(PowerError::Limit("VCD declarations or signal bits"));
        }
        let digital = !matches!(kind.as_str(), "real" | "realtime" | "string");
        if id.len() > self.limits.max_name_bytes {
            return Err(PowerError::Limit("VCD identifier length"));
        }
        let binding = self.ids.entry(id.clone()).or_insert_with(|| Binding {
            width,
            digital,
            bits: Vec::new(),
        });
        if width != binding.width || digital != binding.digital {
            return Err(malformed());
        }
        if !digital {
            return Ok(());
        }
        let reference = signal_name(reference);
        let (reference, range) = match tail {
            [] => reference
                .strip_suffix(']')
                .and_then(|name| name.rsplit_once('['))
                .map_or((reference, None), |(base, range)| (base, Some(range))),
            [range] => (
                reference,
                Some(
                    range
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .ok_or_else(malformed)?,
                ),
            ),
            _ => return Err(malformed()),
        };
        let (first, last) = match range {
            Some(range) => {
                let (first, last) = range.split_once(':').unwrap_or((range, range));
                let first = first.parse::<i32>().map_err(|_| malformed())?;
                let last = last.parse::<i32>().map_err(|_| malformed())?;
                if u64::from(first.abs_diff(last)) + 1 != width as u64 {
                    return Err(malformed());
                }
                (first, last)
            }
            None => (width as i32 - 1, 0),
        };
        let prefix = match self.scope {
            Some(scope) if scope == self.path => "",
            Some(scope) => match self
                .path
                .strip_prefix(scope)
                .and_then(|p| p.strip_prefix('/'))
            {
                Some(path) => path,
                None => return Ok(()),
            },
            None => &self.path,
        };
        let mut name = String::new();
        if !prefix.is_empty() {
            name.push_str(prefix);
            name.push('/');
        }
        name.push_str(&escape_segment(reference));
        let base_len = name.len();
        for position in 0..width {
            if width != 1 || range.is_some() {
                use std::fmt::Write as _;
                name.truncate(base_len);
                let bit = if first <= last {
                    first + position as i32
                } else {
                    first - position as i32
                };
                write!(name, "[{bit}]").expect("writing to a string");
            }
            if name.len() > self.limits.max_name_bytes {
                return Err(PowerError::Limit("VCD signal name length"));
            }
            if let Some(net) = (self.resolve)(&name)
                && let std::collections::hash_map::Entry::Vacant(slot) = self.net_indices.entry(net)
            {
                let index = self.measurements.len();
                slot.insert(index);
                self.measurements.push((net, Measure::default()));
                binding.bits.push((position, index));
            }
        }
        Ok(())
    }

    fn token(&mut self, token: &str) -> Result<(), PowerError> {
        if token.len() > self.limits.max_token_bytes {
            return Err(PowerError::Limit("VCD token length"));
        }
        if let Some(directive) = &self.directive {
            if token == "$end" {
                let directive = self.directive.take().expect("active directive");
                self.directive(&directive)?;
                self.args.clear();
            } else if matches!(
                directive.as_str(),
                "var" | "scope" | "upscope" | "timescale" | "enddefinitions"
            ) {
                if self.args.len() == 5 {
                    return Err(PowerError::input("too many arguments in VCD directive"));
                }
                self.args.push(token.to_owned());
            }
            return Ok(());
        }
        if !self.definitions_done {
            let directive = token
                .strip_prefix('$')
                .filter(|name| !name.is_empty() && *name != "end")
                .ok_or_else(|| PowerError::input("expected VCD header directive"))?;
            self.directive = Some(directive.to_owned());
            return Ok(());
        }
        if self.discard_value_id {
            if self.ids.get(token).is_none_or(|binding| binding.digital) {
                return Err(PowerError::input(format!(
                    "invalid VCD real or string identifier {token:?}"
                )));
            }
            self.discard_value_id = false;
        } else if !self.vector.is_empty() {
            self.change(token, None)?;
            self.vector.clear();
        } else {
            match token.as_bytes()[0] {
                b'#' if !self.dump_block => {
                    let at = token[1..]
                        .parse()
                        .map_err(|_| PowerError::input("invalid VCD timestamp"))?;
                    if at < self.at {
                        return Err(PowerError::input("VCD timestamps must be nondecreasing"));
                    }
                    self.at = at;
                }
                b'$' => match token {
                    "$dumpvars" | "$dumpon" | "$dumpoff" | "$dumpall" if !self.dump_block => {
                        self.dump_block = true;
                    }
                    "$end" if self.dump_block => self.dump_block = false,
                    "$comment" => self.directive = Some("comment".into()),
                    _ => {
                        return Err(PowerError::input(format!(
                            "unexpected VCD directive {token:?}"
                        )));
                    }
                },
                b'b' | b'B' => {
                    let bits = &token.as_bytes()[1..];
                    if bits.len() > self.limits.max_signal_width {
                        return Err(PowerError::Limit("VCD signal width"));
                    }
                    if bits.is_empty() || bits.iter().any(|&value| Level::parse(value).is_none()) {
                        return Err(PowerError::input("invalid VCD vector value"));
                    }
                    self.vector.extend_from_slice(bits);
                }
                b'r' | b'R' | b's' | b'S' if token.len() > 1 => self.discard_value_id = true,
                value
                    if token.len() > 1
                        && let Some(level) = Level::parse(value) =>
                {
                    self.change(&token[1..], Some(level))?;
                }
                _ => {
                    return Err(PowerError::input(format!(
                        "invalid VCD value change {token:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn change(&mut self, id: &str, scalar: Option<Level>) -> Result<(), PowerError> {
        let binding = self.ids.get(id).ok_or_else(|| {
            PowerError::input(format!(
                "VCD change references undeclared identifier {id:?}"
            ))
        })?;
        // Simulators can encode unknown real values with a scalar X.
        if !binding.digital && scalar == Some(Level::Unknown) {
            return Ok(());
        }
        if !binding.digital {
            return Err(PowerError::input(
                "digital value assigned to a VCD real or string",
            ));
        }
        let padding = binding.width.saturating_sub(self.vector.len());
        if self.vector.len() > binding.width
            || (binding.width > 1 && scalar.is_some_and(|x| x != Level::Unknown))
        {
            return Err(PowerError::input("VCD value exceeds declared signal width"));
        }
        for &(position, index) in &binding.bits {
            let level = if let Some(level) = scalar {
                level
            } else if position < padding {
                match self.vector[0] {
                    b'0' | b'1' => Level::Zero,
                    _ => Level::Unknown,
                }
            } else {
                Level::parse(self.vector[position - padding]).expect("validated VCD bit")
            };
            self.measurements[index]
                .1
                .change(level, self.at, self.window);
        }
        Ok(())
    }
}

/// Reads a VCD stream. Each resolved canonical net is measured once, even when VCD declares
/// aliases. X and Z consume time, with transitions counted only between adjacent known values.
pub fn read(
    reader: impl BufRead,
    scope: Option<&str>,
    window: Window,
    limits: &PowerLimits,
    resolve: impl FnMut(&str) -> Option<NetRow>,
) -> Result<BTreeMap<NetRow, Activity>, PowerError> {
    if window.end.is_some_and(|end| end <= window.start) {
        return Err(PowerError::input(
            "VCD measurement window must have positive duration",
        ));
    }
    let mut lines = Lines::new(reader, limits.max_trace_bytes, limits.max_line_bytes);
    let mut parser = Parser {
        scope: scope
            .map(|path| path.trim_matches('/'))
            .filter(|path| !path.is_empty()),
        window,
        limits,
        resolve,
        path: String::new(),
        scope_offsets: Vec::new(),
        declarations: 0,
        declared_bits: 0,
        definitions_done: false,
        timescale: None,
        at: 0,
        directive: None,
        args: Vec::new(),
        dump_block: false,
        vector: Vec::new(),
        discard_value_id: false,
        ids: HashMap::new(),
        net_indices: FxHashMap::default(),
        measurements: Vec::new(),
    };
    while let Some(line) = lines.next()? {
        for token in line.split_ascii_whitespace() {
            parser.token(token)?;
        }
    }
    if !parser.definitions_done
        || parser.directive.is_some()
        || parser.dump_block
        || !parser.vector.is_empty()
        || parser.discard_value_id
    {
        return Err(PowerError::input("truncated VCD stream"));
    }
    let end = window.end.unwrap_or(parser.at);
    if end > parser.at || end <= window.start {
        return Err(PowerError::input(
            "VCD measurement window must have positive duration within the dump",
        ));
    }
    let seconds = (end - window.start) as f64 * parser.timescale.expect("validated VCD timescale");
    Ok(parser
        .measurements
        .into_iter()
        .map(|(net, stats)| (net, stats.activity(end, window, seconds)))
        .collect())
}
