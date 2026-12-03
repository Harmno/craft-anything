//! Unreal 5 packages as IoStore containers store them ("zen" packages): one chunk holding a
//! summary, the package's names, its bulk-data map, its import and export maps, the order its
//! exports are written in, and then the exports' data.
//!
//! Read as observed in cooked Unreal 5 games, from the summary on:
//! - the summary: a "has versioning info" flag, the header size (where the exports' data starts),
//!   the package's name, its flags, the cooked header size, then the offsets of the imported
//!   export hashes, the import map, the export map, the export bundle entries and what follows
//!   them (five offsets up to Unreal 5.2, seven from 5.3, which keeps the order);
//! - versioning info when flagged: a version, the package file versions, the licensee version
//!   and the custom versions;
//! - the names as a batch: a count, the strings' byte length, a hash version, a 64-bit hash per
//!   name, a two-byte big-endian header per name (top bit: UTF-16; the rest: its length) and the
//!   strings;
//! - from Unreal 5.1 a bulk-data map: its byte size, then 32 bytes per entry (offset, duplicate
//!   offset, size, flags);
//! - an export: 72 bytes (serial offset and size, name, outer, class, super, template, a hash,
//!   object flags and filter flags);
//! - an export bundle entry: an export's index and a command (create or serialize); the exports'
//!   data follows the header in serialize order.
//!
//! Unreal 4's IoStore packages (4.25–4.27, before the versioning flag) are refused.

use crate::common::FormatError;
use crate::unreal_pak::Cur;
use serde::Serialize;

/// Package flag: properties are written without names.
pub const UNVERSIONED_PROPERTIES: u32 = 0x2000;
const EXPORT_SIZE: usize = 72;
const SERIALIZE: u32 = 1;

/// One export and where its data is in the package chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZenExport {
    pub name: String,
    pub start: usize,
    pub size: usize,
}

/// One entry of the bulk-data map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Resource {
    pub offset: u64,
    pub size: u64,
    pub flags: u32,
}

/// What a zen package's chunk says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZenPackage {
    pub name: String,
    pub flags: u32,
    pub names: Vec<String>,
    pub resources: Vec<Resource>,
    pub exports: Vec<ZenExport>,
}

impl ZenPackage {
    /// Whether its properties are written without names.
    pub fn unversioned(&self) -> bool {
        self.flags & UNVERSIONED_PROPERTIES != 0
    }
}

/// A name batch: the names and where the batch ends.
fn names(data: &[u8], at: usize) -> Result<(Vec<String>, usize), FormatError> {
    let mut c = Cur::new(data.get(at..).ok_or_else(|| FormatError::Truncated("names".into()))?);
    let count = c.u32("name count")? as usize;
    if count == 0 {
        return Ok((Vec::new(), at + 4));
    }
    let bytes = c.u32("name bytes")? as usize;
    c.u64("name hash version")?;
    if count.saturating_mul(10).saturating_add(bytes) > data.len() {
        return Err(FormatError::Malformed(format!("{count} names don't fit")));
    }
    c.take(count * 8, "name hashes")?;
    let headers = c.take(count * 2, "name headers")?;
    let strings = c.take(bytes, "names")?;
    let mut s = Cur::new(strings);
    let mut out = Vec::with_capacity(count);
    for h in headers.as_chunks::<2>().0 {
        let wide = h[0] & 0x80 != 0;
        let len = (usize::from(h[0] & 0x7f) << 8) | usize::from(h[1]);
        if wide {
            if !s.position().is_multiple_of(2) {
                s.take(1, "name alignment")?;
            }
            let units: Vec<u16> = s.take(len * 2, "name")?.as_chunks::<2>().0.iter().map(|u| u16::from_le_bytes(*u)).collect();
            out.push(String::from_utf16_lossy(&units));
        } else {
            out.push(String::from_utf8_lossy(s.take(len, "name")?).into_owned());
        }
    }
    Ok((out, at + c.position()))
}

fn mapped(names: &[String], index: u32) -> Option<&str> {
    names.get((index & 0x3FFF_FFFF) as usize).map(String::as_str)
}

/// Read a zen package from its chunk.
pub fn package(data: &[u8]) -> Result<ZenPackage, FormatError> {
    let mut c = Cur::new(data);
    let versioned = c.u32("versioning flag")?;
    if versioned > 1 {
        return Err(FormatError::Unsupported("Unreal 4 IoStore packages (before Unreal 5)".into()));
    }
    let header_size = c.u32("header size")? as usize;
    let name_index = c.u32("package name")?;
    c.u32("package name number")?;
    let flags = c.u32("package flags")?;
    c.u32("cooked header size")?;
    if header_size > data.len() {
        return Err(FormatError::Truncated(format!("a {header_size}-byte package header")));
    }
    let fixed = c.position();
    let mut last = None;
    for k in [7usize, 5] {
        match layout(data, fixed, k, versioned == 1, header_size) {
            Ok((offsets, names, resources)) => return finish(data, &offsets, names, resources, flags, name_index, header_size),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| FormatError::Malformed("not a zen package".into())))
}

type Layout = (Vec<usize>, Vec<String>, Vec<Resource>);

/// The offsets, names and bulk-data map, when the summary has `k` offsets.
fn layout(data: &[u8], fixed: usize, k: usize, versioned: bool, header_size: usize) -> Result<Layout, FormatError> {
    let mut c = Cur::new(data);
    c.take(fixed, "summary")?;
    let offsets = (0..k)
        .map(|_| c.i32("offset").and_then(|o| usize::try_from(o).map_err(|_| FormatError::Malformed("a negative offset".into()))))
        .collect::<Result<Vec<_>, _>>()?;
    if offsets.windows(2).any(|w| w[0] > w[1]) || offsets.last().is_some_and(|o| *o > header_size) {
        return Err(FormatError::Malformed("the package's offsets are out of order".into()));
    }
    if versioned {
        c.u32("zen version")?;
        c.take(12, "package versions")?;
        let customs = c.count("custom versions", 20)?;
        c.take(customs * 20, "custom versions")?;
    }
    let (names, end) = names(data, c.position())?;
    let first = offsets[0];
    if end > first {
        return Err(FormatError::Malformed("the names run past the import hashes".into()));
    }
    let mut resources = Vec::new();
    if end + 8 <= first {
        let mut r = Cur::new(&data[end..first]);
        let size = r.i64("bulk data map size")?;
        if usize::try_from(size).ok().is_some_and(|s| s.is_multiple_of(32) && end + 8 + s == first) {
            for _ in 0..size / 32 {
                let offset = r.i64("bulk offset")?;
                r.i64("duplicate offset")?;
                let size = r.i64("bulk size")?;
                let flags = r.u32("bulk flags")?;
                r.u32("padding")?;
                resources.push(Resource { offset: u64::try_from(offset).unwrap_or(u64::MAX), size: u64::try_from(size).unwrap_or(0), flags });
            }
        }
    }
    Ok((offsets, names, resources))
}

fn finish(
    data: &[u8],
    offsets: &[usize],
    names: Vec<String>,
    resources: Vec<Resource>,
    flags: u32,
    name_index: u32,
    header_size: usize,
) -> Result<ZenPackage, FormatError> {
    let (export_map, entries, entries_end) = (offsets[2], offsets[3], offsets[4]);
    let span = entries.checked_sub(export_map).ok_or_else(|| FormatError::Malformed("export map".into()))?;
    if !span.is_multiple_of(EXPORT_SIZE) || !(entries_end - entries).is_multiple_of(8) {
        return Err(FormatError::Malformed("the export map doesn't fit its space".into()));
    }
    let mut c = Cur::new(&data[export_map..entries]);
    let mut raw = Vec::with_capacity(span / EXPORT_SIZE);
    for _ in 0..span / EXPORT_SIZE {
        c.u64("serial offset")?;
        let size = c.u64("serial size")?;
        let name = c.u32("export name")?;
        c.take(EXPORT_SIZE - 20, "export fields")?;
        let name = mapped(&names, name).ok_or_else(|| FormatError::Malformed(format!("export name {name}")))?.to_string();
        raw.push((name, usize::try_from(size).map_err(|_| FormatError::Malformed("export size".into()))?));
    }
    let mut placed: Vec<Option<ZenExport>> = vec![None; raw.len()];
    let mut at = header_size;
    let mut c = Cur::new(&data[entries..entries_end]);
    for _ in 0..(entries_end - entries) / 8 {
        let index = c.u32("export index")? as usize;
        let command = c.u32("export command")?;
        if command != SERIALIZE {
            continue;
        }
        let (name, size) = raw.get(index).ok_or_else(|| FormatError::Malformed(format!("export bundle names export {index}")))?;
        let end = at.checked_add(*size).filter(|e| *e <= data.len()).ok_or_else(|| FormatError::Truncated(format!("export {name}'s data")))?;
        if let Some(slot) = placed.get_mut(index).filter(|s| s.is_none()) {
            *slot = Some(ZenExport { name: name.clone(), start: at, size: *size });
        }
        at = end;
    }
    let exports = placed.into_iter().flatten().collect();
    Ok(ZenPackage { name: mapped(&names, name_index).unwrap_or_default().to_string(), flags, names, resources, exports })
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_anything_testkit::games::unreal_zen_package;

    #[test]
    fn exports_are_found_in_serialize_order_after_the_header() {
        for modern in [true, false] {
            let pkg = unreal_zen_package("T_Rock", &[("Second", vec![2; 5]), ("T_Rock", vec![1; 9])], modern, &[]);
            let p = package(&pkg).unwrap();
            assert_eq!(p.name, "/Game/T_Rock");
            assert!(p.unversioned());
            let rock = p.exports.iter().find(|e| e.name == "T_Rock").unwrap();
            let second = p.exports.iter().find(|e| e.name == "Second").unwrap();
            assert_eq!(&pkg[rock.start..rock.start + rock.size], &[1; 9]);
            assert!(second.start > rock.start, "the bundle serializes T_Rock first");
        }
    }

    #[test]
    fn the_bulk_data_map_is_read_when_present() {
        let pkg = unreal_zen_package("T", &[("T", vec![0; 4])], true, &[(0, 64, 0x100)]);
        assert_eq!(package(&pkg).unwrap().resources, [Resource { offset: 0, size: 64, flags: 0x100 }]);
    }

    #[test]
    fn damaged_packages_are_errors_not_panics() {
        let pkg = unreal_zen_package("T", &[("T", vec![7; 16])], true, &[(0, 8, 0)]);
        for cut in 0..pkg.len() {
            let _ = package(&pkg[..cut]);
        }
        let mut old = pkg.clone();
        old[..4].copy_from_slice(&0x1234u32.to_le_bytes());
        assert!(matches!(package(&old), Err(FormatError::Unsupported(_))));
    }

    #[test]
    fn wide_names_are_read() {
        let mut batch = 2u32.to_le_bytes().to_vec();
        let wide: Vec<u8> = "Ä".encode_utf16().flat_map(u16::to_le_bytes).collect();
        batch.extend_from_slice(&((1 + 1 + wide.len()) as u32).to_le_bytes());
        batch.extend_from_slice(&0u64.to_le_bytes());
        batch.extend_from_slice(&[0; 16]);
        batch.extend_from_slice(&[0, 1, 0x80, 1]);
        batch.push(b'a');
        batch.push(0);
        batch.extend_from_slice(&wide);
        assert_eq!(names(&batch, 0).unwrap().0, ["a", "Ä"]);
    }
}
