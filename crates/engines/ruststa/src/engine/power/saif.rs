// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Streaming reader for SAIF net and port activity.

use std::collections::BTreeMap;
use std::io::BufRead;

use rusteda_core::names::escape_segment;

use super::stream::{Lexer, Token, time_scale};
use super::{Activity, NetRow, PowerError, PowerLimits};

#[derive(Debug, Default)]
struct Counts {
    zero: Option<u64>,
    one: Option<u64>,
    unknown: Option<u64>,
    high_impedance: Option<u64>,
    transitions: Option<u64>,
}

impl Counts {
    fn activity(self, duration: u64, scale: f64) -> Result<Activity, PowerError> {
        let one = self.one.unwrap_or(0);
        let occupied = [
            self.zero.unwrap_or(0),
            one,
            self.unknown.unwrap_or(0),
            self.high_impedance.unwrap_or(0),
        ];
        if occupied.iter().map(|&n| u128::from(n)).sum::<u128>() > u128::from(duration) {
            return Err(PowerError::input("SAIF state times exceed DURATION"));
        }
        Ok(Activity::from_density(
            one as f64 / duration as f64,
            self.transitions.unwrap_or(0) as f64 / (duration as f64 * scale),
        ))
    }
}

fn read_counts<R: BufRead>(lexer: &mut Lexer<R>, max_depth: usize) -> Result<Counts, PowerError> {
    let mut counts = Counts::default();
    loop {
        match lexer.token()? {
            Token::Punct(b')') => break,
            Token::Punct(b'(') => {}
            _ => return Err(lexer.error("expected a count group")),
        }
        let name = lexer.word()?;
        let field = match name.as_str() {
            "T0" => &mut counts.zero,
            "T1" => &mut counts.one,
            "TX" => &mut counts.unknown,
            "TZ" => &mut counts.high_impedance,
            "TC" => &mut counts.transitions,
            _ => {
                lexer.skip_group(b'(', b')', max_depth)?;
                continue;
            }
        };
        let value = lexer
            .word()?
            .parse()
            .map_err(|_| lexer.error(format!("invalid {name} count")))?;
        if field.replace(value).is_some() {
            return Err(lexer.error(format!("duplicate {name} count")));
        }
        lexer.expect(b')')?;
    }
    Ok(counts)
}

#[derive(Default)]
struct Scope {
    path: String,
    offsets: Vec<usize>,
    /// End of the innermost matching design instance name, if seen.
    design_end: Option<usize>,
    root_end: usize,
}

impl Scope {
    fn push(&mut self, name: &str, design: &str, limits: &PowerLimits) -> Result<(), PowerError> {
        if self.offsets.len() >= limits.max_scope_depth {
            return Err(PowerError::Limit("SAIF instance depth"));
        }
        self.offsets.push(self.path.len());
        if !self.path.is_empty() {
            self.path.push('/');
        }
        self.path.push_str(&escape_segment(name));
        if self.path.len() > limits.max_name_bytes {
            return Err(PowerError::Limit("SAIF instance name length"));
        }
        if name == design && self.design_end.is_none() {
            self.design_end = Some(self.path.len());
        }
        if self.offsets.len() == 1 {
            self.root_end = self.path.len();
        }
        Ok(())
    }

    fn pop(&mut self) -> bool {
        let Some(offset) = self.offsets.pop() else {
            return false;
        };
        if self.design_end.is_some_and(|end| end > offset) {
            self.design_end = None;
        }
        self.path.truncate(offset);
        true
    }

    fn resolve(
        &self,
        signal: &str,
        limits: &PowerLimits,
        resolve: &mut impl FnMut(&str) -> Option<NetRow>,
    ) -> Result<Option<NetRow>, PowerError> {
        if self.path.len().saturating_add(signal.len() + 1) > limits.max_name_bytes {
            return Err(PowerError::Limit("SAIF net name length"));
        }
        if self.path.is_empty() {
            return Ok(resolve(signal));
        }
        let name = format!("{}/{signal}", self.path);
        let end = self.design_end.unwrap_or(self.root_end);
        Ok(resolve(&name[end + 1..]).or_else(|| resolve(&name)))
    }
}

/// Reads SAIF statistics without retaining a syntax tree. The design name selects a nested
/// instance when present. Otherwise, net paths are relative to the outermost instance.
pub fn read(
    reader: impl BufRead,
    design: &str,
    limits: &PowerLimits,
    mut resolve: impl FnMut(&str) -> Option<NetRow>,
) -> Result<BTreeMap<NetRow, Activity>, PowerError> {
    let mut lexer = Lexer::new(
        reader,
        limits.max_trace_bytes,
        limits.max_token_bytes,
        b"()",
        "SAIF",
    );
    lexer.expect(b'(')?;
    if lexer.word()? != "SAIFILE" {
        return Err(lexer.error("expected SAIFILE"));
    }
    let mut scope = Scope::default();
    let mut scale = None;
    let mut duration = None;
    let mut declarations = 0usize;
    let mut data = BTreeMap::new();
    loop {
        match lexer.token()? {
            Token::Punct(b')') if !scope.pop() => break,
            Token::Punct(b')') => {}
            Token::Punct(b'(') => match lexer.word()?.as_str() {
                "TIMESCALE" if scope.offsets.is_empty() && scale.is_none() => {
                    let one = lexer.word()?;
                    scale = Some(match lexer.token()? {
                        Token::Punct(b')') => time_scale(&[one])?,
                        Token::Text(two) => {
                            lexer.expect(b')')?;
                            time_scale(&[one, two])?
                        }
                        _ => return Err(lexer.error("invalid TIMESCALE")),
                    });
                }
                "DURATION" if scope.offsets.is_empty() && duration.is_none() => {
                    duration = Some(
                        lexer
                            .word()?
                            .parse::<u64>()
                            .map_err(|_| lexer.error("invalid DURATION"))?,
                    );
                    lexer.expect(b')')?;
                }
                "TIMESCALE" | "DURATION" => {
                    return Err(lexer.error("duplicate or misplaced SAIF header"));
                }
                "INSTANCE" => {
                    declarations = count_declaration(declarations, limits)?;
                    let name = lexer.word()?;
                    scope.push(&unescape_saif(&name), design, limits)?;
                }
                "NET" | "PORT" => loop {
                    match lexer.token()? {
                        Token::Punct(b')') => break,
                        Token::Punct(b'(') => {
                            declarations = count_declaration(declarations, limits)?;
                            let name = lexer.word()?;
                            let net = scope.resolve(
                                &escape_segment(&unescape_saif(&name)),
                                limits,
                                &mut resolve,
                            )?;
                            let counts = read_counts(&mut lexer, limits.max_scope_depth)?;
                            if let Some(net) = net {
                                data.entry(net).or_insert(counts);
                            }
                        }
                        _ => return Err(lexer.error("expected SAIF net statistics")),
                    }
                },
                _ => lexer.skip_group(b'(', b')', limits.max_scope_depth)?,
            },
            _ => return Err(lexer.error("expected SAIF group")),
        }
    }
    if lexer.next()?.is_some() {
        return Err(lexer.error("trailing data after SAIFILE"));
    }
    let duration = duration
        .filter(|&d| d > 0)
        .ok_or_else(|| lexer.error("missing positive DURATION"))?;
    let scale = scale.ok_or_else(|| lexer.error("missing TIMESCALE"))?;
    data.into_iter()
        .map(|(net, counts)| Ok((net, counts.activity(duration, scale)?)))
        .collect()
}

fn count_declaration(count: usize, limits: &PowerLimits) -> Result<usize, PowerError> {
    if count >= limits.max_signals {
        Err(PowerError::Limit("SAIF declarations"))
    } else {
        Ok(count + 1)
    }
}

fn unescape_saif(name: &str) -> String {
    let mut chars = name.chars();
    let mut result = String::with_capacity(name.len());
    while let Some(c) = chars.next() {
        result.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    result
}
