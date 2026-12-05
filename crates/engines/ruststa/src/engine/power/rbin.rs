// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Standalone little-endian power table for downstream physical-design tools.
//!
//! Layout: magic, u32 version, u32 corner count, corner records, and a u64 XXH3 checksum
//! of all preceding bytes. Each corner has a length-prefixed UTF-8 name, f64 nominal voltage,
//! u32 instance count and instance records. Each instance has a length-prefixed canonical name
//! and four f64 values in watts (internal, switching, leakage, total). Names use u32 byte lengths.
//! Corners and instance names are in ascending UTF-8 byte order.

use std::fs::{File, rename};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use xxhash_rust::xxh3::xxh3_64;

use super::{Power, PowerError, PowerLimits, PowerReport};

pub const MAGIC: &[u8; 8] = b"RPWR0001";
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct StoredInstance {
    pub name: String,
    pub power: Power,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredCorner {
    pub corner: String,
    pub nominal_voltage_v: f64,
    pub instances: Vec<StoredInstance>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PowerTable {
    pub corners: Vec<StoredCorner>,
}

/// Encodes all report corners, independent of report presentation order and elapsed time.
pub fn write(report: &PowerReport, limits: &PowerLimits) -> Result<Vec<u8>, PowerError> {
    let count = bounded_count(
        report.corners.len(),
        limits.max_corners,
        "power.rbin corner count",
    )?;
    let mut image = Vec::new();
    extend(&mut image, MAGIC, limits)?;
    extend(&mut image, &VERSION.to_le_bytes(), limits)?;
    extend(&mut image, &count.to_le_bytes(), limits)?;
    let mut corners: Vec<_> = report.corners.iter().collect();
    corners.sort_unstable_by(|a, b| a.corner.cmp(&b.corner));
    let mut last = None;
    for corner in corners {
        check_order(last, &corner.corner)?;
        last = Some(&corner.corner);
        put_name(&mut image, &corner.corner, limits)?;
        put_number(&mut image, corner.nominal_voltage_v, limits)?;
        let count = bounded_count(
            corner.instances.len(),
            limits.max_instances,
            "power.rbin instance count",
        )?;
        extend(&mut image, &count.to_le_bytes(), limits)?;
        let mut instances: Vec<_> = corner.instances.iter().collect();
        instances.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut last = None;
        for instance in instances {
            check_order(last, &instance.name)?;
            last = Some(&instance.name);
            put_name(&mut image, &instance.name, limits)?;
            for value in instance.power.values() {
                put_number(&mut image, value, limits)?;
            }
        }
    }
    let checksum = xxh3_64(&image);
    extend(&mut image, &checksum.to_le_bytes(), limits)?;
    Ok(image)
}

fn extend(image: &mut Vec<u8>, bytes: &[u8], limits: &PowerLimits) -> Result<(), PowerError> {
    if bytes.len() > limits.max_rbin_bytes.saturating_sub(image.len()) {
        return Err(PowerError::Limit("power.rbin byte length"));
    }
    image.extend_from_slice(bytes);
    Ok(())
}

fn put_name(image: &mut Vec<u8>, name: &str, limits: &PowerLimits) -> Result<(), PowerError> {
    let length = bounded_count(name.len(), limits.max_name_bytes, "power.rbin name length")?;
    extend(image, &length.to_le_bytes(), limits)?;
    extend(image, name.as_bytes(), limits)
}

fn put_number(image: &mut Vec<u8>, value: f64, limits: &PowerLimits) -> Result<(), PowerError> {
    if !value.is_finite() {
        return Err(PowerError::input("power.rbin contains a non-finite value"));
    }
    let value = if value == 0.0 { 0.0 } else { value };
    extend(image, &value.to_le_bytes(), limits)
}

fn bounded_count(value: usize, limit: usize, name: &'static str) -> Result<u32, PowerError> {
    if value > limit {
        return Err(PowerError::Limit(name));
    }
    u32::try_from(value).map_err(|_| PowerError::Limit(name))
}

fn check_order(previous: Option<&str>, name: &str) -> Result<(), PowerError> {
    if name.is_empty() || previous.is_some_and(|prev| prev >= name) {
        return Err(PowerError::input(
            "noncanonical or duplicate name in power.rbin",
        ));
    }
    Ok(())
}

/// Writes a complete image and then publishes it with an atomic rename.
pub fn write_file(
    path: &Path,
    report: &PowerReport,
    limits: &PowerLimits,
) -> Result<(), PowerError> {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    let bytes = write(report, limits)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let (temp, mut file) = loop {
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".power-{}-{nonce}.tmp", std::process::id()));
        match File::create_new(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(PowerError::Io)
}

struct Reader<'a> {
    remaining: &'a [u8],
    limits: &'a PowerLimits,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], PowerError> {
        let (bytes, rest) = self
            .remaining
            .split_at_checked(n)
            .ok_or_else(|| PowerError::input("truncated power.rbin"))?;
        self.remaining = rest;
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32, PowerError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("u32 bytes"),
        ))
    }

    fn number(&mut self) -> Result<f64, PowerError> {
        let value = f64::from_le_bytes(self.take(8)?.try_into().expect("f64 bytes"));
        if value.is_finite() {
            Ok(value)
        } else {
            Err(PowerError::input("non-finite power.rbin value"))
        }
    }

    fn name(&mut self) -> Result<&'a str, PowerError> {
        let count = self.u32()? as usize;
        if count > self.limits.max_name_bytes {
            return Err(PowerError::Limit("power.rbin name length"));
        }
        std::str::from_utf8(self.take(count)?)
            .map_err(|_| PowerError::input("invalid power.rbin name"))
    }

    fn count(
        &mut self,
        limit: usize,
        smallest_record: usize,
        name: &'static str,
    ) -> Result<usize, PowerError> {
        let count = self.u32()? as usize;
        if count > limit {
            return Err(PowerError::Limit(name));
        }
        if count > self.remaining.len() / smallest_record {
            return Err(PowerError::input("truncated power.rbin records"));
        }
        Ok(count)
    }

    fn corner(&mut self, previous: Option<&str>) -> Result<StoredCorner, PowerError> {
        let corner = self.name()?;
        check_order(previous, corner)?;
        let nominal_voltage_v = self.number()?;
        let count = self.count(self.limits.max_instances, 37, "power.rbin instance count")?;
        let mut instances = Vec::with_capacity(count);
        let mut last = None;
        for _ in 0..count {
            let name = self.name()?;
            check_order(last, name)?;
            last = Some(name);
            let power = Power {
                internal_w: self.number()?,
                switching_w: self.number()?,
                leakage_w: self.number()?,
                total_w: self.number()?,
            };
            instances.push(StoredInstance {
                name: name.to_owned(),
                power,
            });
        }
        Ok(StoredCorner {
            corner: corner.to_owned(),
            nominal_voltage_v,
            instances,
        })
    }
}

/// Verifies the checksum, format and limits before returning corner and instance records.
pub fn read(image: &[u8], limits: &PowerLimits) -> Result<PowerTable, PowerError> {
    if image.len() > limits.max_rbin_bytes {
        return Err(PowerError::Limit("power.rbin byte length"));
    }
    if image.len() < 24 || !image.starts_with(MAGIC) {
        return Err(PowerError::input("invalid or truncated power.rbin header"));
    }
    let (body, footer) = image.split_at(image.len() - 8);
    let expected = u64::from_le_bytes(footer.try_into().expect("checksum bytes"));
    if xxh3_64(body) != expected {
        return Err(PowerError::input("power.rbin checksum mismatch"));
    }
    let mut reader = Reader {
        remaining: &body[MAGIC.len()..],
        limits,
    };
    if reader.u32()? != VERSION {
        return Err(PowerError::input("unsupported power.rbin version"));
    }
    let count = reader.count(limits.max_corners, 17, "power.rbin corner count")?;
    let mut corners: Vec<StoredCorner> = Vec::with_capacity(count);
    for _ in 0..count {
        corners.push(reader.corner(corners.last().map(|corner| corner.corner.as_str()))?);
    }
    if !reader.remaining.is_empty() {
        return Err(PowerError::input("trailing bytes in power.rbin"));
    }
    Ok(PowerTable { corners })
}
