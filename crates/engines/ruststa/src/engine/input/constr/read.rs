// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Extension of the pinned SDC reader for generated clocks. The shared evaluator
//! still evaluates expressions, Tcl substitutions, queries, and unit changes.

use std::{collections::BTreeMap, ops::Range};

use rusteda_formats::sdc::{self, CmdKind, Diag, Env, Limits, Obj, Sdc, Source};

const GENERATED: &str = "create_generated_clock";
const MARKER: &str = "__ruststa_generated_clock_";

/// Evaluates RustSTA SDC with the pinned Tcl subset and generated clock extension.
pub fn read_sdc(source: &Source, env: &Env, limits: &Limits) -> Sdc {
    let (mut original, _) = sdc::read(std::slice::from_ref(source), env, limits);
    let diagnostics: Vec<_> = original
        .diags
        .iter()
        .filter(|d| d.code == "D0010" && d.message.starts_with("command 'create_generated_clock'"))
        .filter_map(|d| d.location.clone())
        .collect();
    if diagnostics.is_empty() {
        return original;
    }

    let mut sources = BTreeMap::new();
    sources.insert(source.name.clone(), source.text.clone());
    for name in diagnostics.iter().map(|loc| &loc.file) {
        if sources.contains_key(name) {
            continue;
        }
        // The shared evaluator has already resolved and loaded this source. Virtual sources
        // are also readable here, so the exact same include can take part in the second pass.
        let text = limits.virtual_sources.get(name).cloned().or_else(|| {
            let path = std::path::Path::new(name);
            (std::fs::metadata(path).ok()?.len() <= 16 * 1024 * 1024)
                .then(|| std::fs::read_to_string(path).ok())
                .flatten()
        });
        if let Some(text) = text {
            sources.insert(name.clone(), text);
        }
    }

    let mut specs = BTreeMap::new();
    let mut edits = BTreeMap::<String, BTreeMap<usize, (usize, String)>>::new();
    for loc in diagnostics {
        let Some(text) = sources.get(&loc.file) else {
            continue;
        };
        let Some(start) = line_offset(text, loc.line, loc.column) else {
            continue;
        };
        let replacements = edits.entry(loc.file.clone()).or_default();
        if replacements.contains_key(&start) {
            continue;
        }
        let marker = format!("{MARKER}{}", specs.len());
        let Some(tail) = text.get(start..).and_then(|t| t.strip_prefix(GENERATED)) else {
            continue;
        };
        match replacement(tail, &marker, limits.max_depth as usize) {
            Ok((consumed, replacement, spec)) => {
                let end = start + GENERATED.len() + consumed;
                let lines = text[start..end].bytes().filter(|&b| b == b'\n').count();
                let retained = replacement.bytes().filter(|&b| b == b'\n').count();
                let replacement = replacement + &" \\\n".repeat(lines.saturating_sub(retained));
                replacements.insert(start, (end, replacement));
                specs.insert(marker, spec);
            }
            Err(message) => {
                original
                    .diags
                    .push(Diag::error("D0120", message).at(loc.file, loc.line, loc.column));
            }
        }
    }
    if specs.is_empty() {
        return original;
    }

    let mut adapted_limits = limits.clone();
    let mut top = source.clone();
    for (name, replacements) in edits {
        let Some(mut text) = sources.remove(&name) else {
            continue;
        };
        for (start, (end, replacement)) in replacements.into_iter().rev() {
            text.replace_range(start..end, &replacement);
        }
        if name == source.name {
            top.text = text;
        } else {
            adapted_limits.virtual_sources.insert(name, text);
        }
    }
    let (mut parsed, _) = sdc::read(&[top], env, &adapted_limits);
    // Keep source file hashes from the original pass.
    parsed.sources = original.sources;
    parsed
        .diags
        .extend(original.diags.into_iter().filter(|d| d.code == "D0120"));
    let mut scale = 1.0;
    parsed.cmds.retain_mut(|cmd| {
        if let CmdKind::SetClockLatency {
            objects: Obj::Names(names),
            delay,
            ..
        } = &cmd.kind
            && names.len() == 1
            && specs.contains_key(&names[0])
        {
            scale = *delay;
            return false;
        }
        let CmdKind::SetClockGroups {
            name,
            comment,
            groups,
            ..
        } = &mut cmd.kind
        else {
            return true;
        };
        let Some(Obj::Names(marker)) = groups.first() else {
            return true;
        };
        let Some(spec) = marker.first().and_then(|id| specs.get(id)) else {
            return true;
        };
        match spec.decode(name.take(), comment.take(), groups, scale) {
            Ok(kind) => cmd.kind = kind,
            Err(err) => {
                let file = parsed
                    .sources
                    .get(cmd.source as usize)
                    .map_or(source.name.as_str(), |s| s.path.as_str());
                parsed
                    .diags
                    .push(Diag::error("D0120", err).at(file, cmd.line, cmd.col));
                return false;
            }
        }
        scale = 1.0;
        true
    });
    parsed
}

fn line_offset(text: &str, line: u32, col: u32) -> Option<usize> {
    let start = if line == 1 {
        0
    } else {
        text.match_indices('\n')
            .nth(line.checked_sub(2)? as usize)?
            .0
            + 1
    };
    Some(start + col.checked_sub(1)? as usize)
}

#[derive(Default)]
struct Adapted {
    master: bool,
    invert: bool,
    combinational: bool,
    add: bool,
    numeric: Vec<&'static str>,
}

impl Adapted {
    fn decode(
        &self,
        name: Option<String>,
        comment: Option<String>,
        groups: &mut Vec<Obj>,
        scale: f64,
    ) -> Result<CmdKind, String> {
        let mut groups = std::mem::take(groups).into_iter().skip(1);
        let source = groups.next().ok_or("missing generated clock source")?;
        let objects = groups.next().ok_or("missing generated clock targets")?;
        let master_clock = if self.master { groups.next() } else { None };
        let (mut divide_by, mut multiply_by, mut duty_cycle, mut edges, mut edge_shift) =
            (None, None, None, None, None);
        for (&option, objects) in self.numeric.iter().zip(groups) {
            let Obj::Names(names) = objects else {
                return Err(format!("{option} requires numeric values"));
            };
            let numbers: Vec<_> = names
                .iter()
                .flat_map(|n| n.split_ascii_whitespace())
                .collect();
            let bad = || format!("invalid {option} on create_generated_clock");
            match (option, numbers.as_slice()) {
                ("-divide_by", [value]) => {
                    divide_by = Some(value.parse::<u32>().map_err(|_| bad())?)
                }
                ("-multiply_by", [value]) => {
                    multiply_by = Some(value.parse::<u32>().map_err(|_| bad())?)
                }
                ("-duty_cycle", [value]) => {
                    duty_cycle = Some(value.parse::<f64>().map_err(|_| bad())?)
                }
                ("-edges", [a, b, c]) => {
                    let edge = |v: &str| v.parse::<u32>().map_err(|_| bad());
                    edges = Some([edge(a)?, edge(b)?, edge(c)?]);
                }
                ("-edge_shift", [a, b, c]) => {
                    let shift = |v: &str| v.parse::<f64>().map(|t| t * scale).map_err(|_| bad());
                    edge_shift = Some([shift(a)?, shift(b)?, shift(c)?]);
                }
                _ => return Err(bad()),
            }
        }
        Ok(CmdKind::CreateGeneratedClock {
            name,
            source,
            master_clock,
            divide_by,
            multiply_by,
            duty_cycle,
            edges,
            edge_shift,
            invert: self.invert,
            combinational: self.combinational,
            add: self.add,
            comment,
            objects,
        })
    }
}

/// Preserve each Tcl word verbatim. Clock groups carry object-query values through the pinned
/// evaluator. A latency record carries the unit multiplier active at the generated command.
fn replacement(
    tail: &str,
    marker: &str,
    max_depth: usize,
) -> Result<(usize, String, Adapted), String> {
    let mut at = 0;
    let mut words = Vec::new();
    while let Some(range) = word(tail.as_bytes(), &mut at, max_depth)? {
        words.push(&tail[range]);
        if words.len() > 32 {
            return Err("too many arguments to create_generated_clock".into());
        }
    }
    let mut adapted = Adapted::default();
    let (mut source, mut target, mut master, mut name, mut comment) =
        (None, None, None, None, None);
    let mut numeric = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut words = words.into_iter();
    while let Some(option) = words.next() {
        if option.starts_with('-') && !seen.insert(option) {
            return Err(format!("repeated {option} on create_generated_clock"));
        }
        fn next<'a>(
            words: &mut impl Iterator<Item = &'a str>,
            option: &str,
        ) -> Result<&'a str, String> {
            words
                .next()
                .ok_or_else(|| format!("{option} requires a value"))
        }
        match option {
            "-source" => source = Some(next(&mut words, option)?),
            "-master_clock" => master = Some(next(&mut words, option)?),
            "-name" => name = Some(next(&mut words, option)?),
            "-comment" => comment = Some(next(&mut words, option)?),
            "-invert" => adapted.invert = true,
            "-combinational" => adapted.combinational = true,
            "-add" => adapted.add = true,
            "-divide_by" | "-multiply_by" | "-duty_cycle" | "-edges" | "-edge_shift" => {
                let key = [
                    "-divide_by",
                    "-multiply_by",
                    "-duty_cycle",
                    "-edges",
                    "-edge_shift",
                ]
                .into_iter()
                .find(|&v| v == option)
                .expect("known option");
                adapted.numeric.push(key);
                numeric.push(next(&mut words, option)?);
            }
            _ if option.starts_with('-') => {
                return Err(format!("unknown create_generated_clock option '{option}'"));
            }
            _ if target.is_none() => target = Some(option),
            _ => return Err("create_generated_clock takes one target collection".into()),
        }
    }
    let source = source.ok_or("create_generated_clock requires -source")?;
    let target = target.ok_or("create_generated_clock requires a target collection")?;
    let mut text = String::new();
    if adapted.numeric.contains(&"-edge_shift") {
        text.push_str(&format!("set_clock_latency -source 1 {marker}; "));
    }
    text.push_str(&format!(
        "set_clock_groups -asynchronous -group {marker} -group {source} -group {target}"
    ));
    if let Some(master) = master {
        adapted.master = true;
        text.push_str(&format!(" -group {master}"));
    }
    if let Some(name) = name {
        text.push_str(&format!(" -name {name}"));
    }
    if let Some(comment) = comment {
        text.push_str(&format!(" -comment {comment}"));
    }
    for value in numeric {
        text.push_str(&format!(" -group {value}"));
    }
    Ok((at, text, adapted))
}

fn word(bytes: &[u8], at: &mut usize, max_depth: usize) -> Result<Option<Range<usize>>, String> {
    while let Some(&b) = bytes.get(*at) {
        match b {
            b' ' | b'\t' | b'\r' => *at += 1,
            b'\\' if bytes.get(*at + 1) == Some(&b'\n') => *at += 2,
            _ => break,
        }
    }
    let start = *at;
    let mut nesting = Vec::new();
    while let Some(&b) = bytes.get(*at) {
        if nesting.is_empty() && (b.is_ascii_whitespace() || matches!(b, b';' | b']' | b'}')) {
            break;
        }
        if b == b'\\' && *at + 1 < bytes.len() {
            if nesting.is_empty() && bytes[*at + 1] == b'\n' {
                break;
            }
            *at += 2;
            continue;
        }
        if nesting.last() == Some(&b) {
            nesting.pop();
        } else {
            let end = match (nesting.last(), b) {
                (Some(b'}'), b'{') => Some(b'}'),
                (Some(b'}'), _) => None,
                (_, b'[') => Some(b']'),
                (Some(b'"'), _) => None,
                (_, b'{') => Some(b'}'),
                (_, b'"') => Some(b'"'),
                _ => None,
            };
            if let Some(end) = end {
                nesting.push(end);
                if nesting.len() > max_depth {
                    return Err("create_generated_clock nesting limit exceeded".into());
                }
            }
        }
        *at += 1;
    }
    if !nesting.is_empty() {
        return Err("unterminated create_generated_clock argument".into());
    }
    Ok((start < *at).then_some(start..*at))
}
