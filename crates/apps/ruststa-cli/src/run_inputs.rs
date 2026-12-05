// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use rusteda_formats::{
    sdc::{self, Sdc},
    spef,
};
use rusteda_workspace::{Error, Hash64, Txn, Upstream, rbin::RbinWriter};
use ruststa::engine::{analysis::ScenarioSpec, input::constr::read_sdc, prop::cppr::CpprMode};

use crate::args::RunArgs;

/// Inputs supplied directly to the timing command, in addition to the base revision.
#[derive(Debug, Clone, Default)]
pub struct RunInputs {
    pub scenarios: Vec<ScenarioSpec>,
    pub spef: BTreeMap<String, PathBuf>,
    pub sdc: Option<Sdc>,
    pub no_cppr: bool,
    pub cppr_mode: CpprMode,
    pub crosstalk: bool,
    pub ccs: bool,
    pub ccs_libs: Vec<PathBuf>,
}

impl RunInputs {
    pub(crate) fn from_args(args: &RunArgs) -> Result<Self, Error> {
        let mut names = BTreeSet::new();
        let scenarios = args
            .scenarios
            .iter()
            .map(|arg| {
                let (name, corners) = assignment(arg, "--scenario")?;
                let (pvt, rc) = corners
                    .split_once(':')
                    .map_or((corners, None), |(pvt, rc)| (pvt, Some(rc)));
                if pvt.is_empty() || rc.is_some_and(|r| r.is_empty() || r.contains(':')) {
                    return Err(Error::usage("--scenario requires NAME=PVT or NAME=PVT:RC"));
                }
                if !names.insert(name) {
                    return Err(Error::usage(format!("repeated scenario name '{name}'")));
                }
                Ok(ScenarioSpec {
                    name: name.into(),
                    pvt_corner: pvt.into(),
                    rc_corner: rc.map(str::to_owned),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut spef = BTreeMap::new();
        for arg in args.rc_corners.iter().chain(&args.spef_files) {
            let (name, file) = assignment(arg, "--rc-corner/--spef-file")?;
            if spef.insert(name.to_string(), PathBuf::from(file)).is_some() {
                return Err(Error::usage(format!("repeated RC corner '{name}'")));
            }
        }
        let sdc = args.sdc.as_deref().map(load_sdc).transpose()?;
        Ok(Self {
            scenarios,
            spef,
            sdc,
            no_cppr: args.no_cppr,
            cppr_mode: if args.cppr_mode == crate::args::CpprModeArg::SamePin {
                CpprMode::SamePin
            } else {
                CpprMode::SameTransition
            },
            crosstalk: args.crosstalk,
            ccs: args.ccs || !args.ccs_libs.is_empty(),
            ccs_libs: args.ccs_libs.clone(),
        })
    }

    pub(crate) fn pvt_names(&self, legacy: &[String]) -> Vec<String> {
        if self.scenarios.is_empty() {
            return legacy.to_vec();
        }
        let mut seen = BTreeSet::new();
        self.scenarios
            .iter()
            .filter_map(|s| seen.insert(&s.pvt_corner).then_some(s.pvt_corner.clone()))
            .collect()
    }
}

pub(crate) fn ccs_sources(
    ws: &rusteda_workspace::Workspace,
    rev: &rusteda_workspace::Revision,
    pvt_names: &[String],
    inputs: &RunInputs,
) -> BTreeMap<String, Vec<PathBuf>> {
    let mut sources = BTreeMap::<String, Vec<PathBuf>>::new();
    if inputs.ccs && inputs.ccs_libs.is_empty() {
        for entry in rev
            .meta()
            .libraries
            .iter()
            .filter(|entry| pvt_names.contains(&entry.corner))
        {
            let path = ws.root().join(&entry.compiled).with_extension("lib");
            if path.is_file() {
                sources.entry(entry.corner.clone()).or_default().push(path);
            }
        }
    }
    sources
}

fn assignment<'a>(arg: &'a str, flag: &str) -> Result<(&'a str, &'a str), Error> {
    arg.split_once('=')
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .ok_or_else(|| Error::usage(format!("{flag} requires NAME=VALUE")))
}

fn load_sdc(path: &Path) -> Result<Sdc, Error> {
    let source = sdc::Source::new(
        path.to_string_lossy(),
        String::from_utf8(read_limited(path, 16 << 20)?)
            .map_err(|_| Error::input_rejected("SDC source is not UTF-8"))?,
    );
    Ok(read_sdc(
        &source,
        &sdc::Env::default(),
        &sdc::Limits::default(),
    ))
}

pub(crate) fn stage_sdc(txn: &mut Txn, sdc: &Sdc) -> Result<(), Error> {
    if let Some(d) = sdc
        .diags
        .iter()
        .find(|d| d.severity == sdc::Severity::Error)
    {
        return Err(Error::input_rejected(format!("{}: {}", d.code, d.message)));
    }
    let sections = sdc.to_sections();
    let mut writer = RbinWriter::new("CONSTR", 1)?;
    for s in &sections {
        writer.section_bytes(u32::from(s.id), s.elem_size, &s.bytes)?;
    }
    txn.add_rbin("constraints", "constraints.rbin", &writer, Upstream::new())?;
    for src in &sdc.sources {
        txn.add_source("constraints", &src.path, Hash64(src.xxh3))?;
    }
    txn.set_summary("constraints", "commands", sdc.cmds.len())?;
    txn.set_summary("constraints", "sources", sdc.sources.len())?;
    Ok(())
}

pub(crate) fn read_spef(path: &Path, limits: spef::Limits) -> Result<String, Error> {
    let bytes = read_limited(path, limits.max_bytes)?;
    spef::decode_source_owned(bytes, limits)
        .map(|d| d.text)
        .map_err(|e| Error::input_rejected(format!("{}: {e}", path.display())))
}

fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|e| Error::io(path, e))?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io(path, e))?;
    if bytes.len() > limit {
        return Err(Error::input_rejected(format!(
            "input byte budget exceeded: {}",
            path.display()
        )));
    }
    Ok(bytes)
}

/// The shared SPEF importer uses numbered CAP records. Accept the explicit *C spelling
/// at the product CLI while putting the same numeric data into the existing physical binder.
pub(crate) fn normalize_spef_cap_records(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("*C ") && !text.contains("*C\t") {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut cap = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let first = trimmed.split_ascii_whitespace().next();
        match first {
            Some("*CAP") => cap = true,
            Some("*CONN" | "*RES" | "*D_NET" | "*END") => cap = false,
            _ => {}
        }
        if cap && first == Some("*C") {
            out.push_str(trimmed[2..].trim_start());
        } else {
            out.push_str(line);
        }
    }
    std::borrow::Cow::Owned(out)
}
