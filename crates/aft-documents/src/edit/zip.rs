//! Only the records for replaced parts are recompressed. A directory offset
//! can move even for an untouched part, but its local record does not change.

mod directory;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Cursor, Write};
use std::ops::Range;

use flate2::{write::DeflateEncoder, Compression, Crc};

use self::directory::{Directory, Record};
use super::EditRefusal;

type Result<T> = std::result::Result<T, EditRefusal>;
const DAMAGED: EditRefusal = EditRefusal::Damaged;

pub(crate) fn replace(
    bytes: &[u8],
    parts: BTreeMap<String, Vec<u8>>,
    limit: u64,
) -> Result<Vec<u8>> {
    replace_and_remove(bytes, parts, BTreeSet::new(), limit)
}

pub(crate) fn replace_and_remove(
    bytes: &[u8],
    mut parts: BTreeMap<String, Vec<u8>>,
    mut remove: BTreeSet<String>,
    limit: u64,
) -> Result<Vec<u8>> {
    if parts.is_empty() && remove.is_empty() {
        return Ok(bytes.to_vec());
    }
    // Use the reader's interpretation of names, including Unicode extra fields.
    let zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| DAMAGED)?;
    let mut directory = Directory::read(bytes)?;
    if zip.len() != directory.records.len() {
        return Err(DAMAGED);
    }
    let mut names = HashSet::new();
    let mut order = Vec::with_capacity(zip.len());
    for (i, record) in directory.records.iter().enumerate() {
        let part = zip.by_index_data(i).map_err(|_| DAMAGED)?;
        if part.encrypted() {
            return Err(EditRefusal::Encrypted);
        }
        let name = part.name().map_err(|_| DAMAGED)?.into_owned();
        if !names.insert(name.clone()) || part.header_start() != record.local as u64 {
            return Err(DAMAGED);
        }
        order.push((record.local, i, name));
    }
    order.sort_unstable_by_key(|&(offset, _, _)| offset);
    let first = order.first().map_or(directory.start, |item| item.0);
    let mut out = bytes.get(..first).ok_or(DAMAGED)?.to_vec();
    let mut deleted = HashSet::new();
    for (n, (offset, index, name)) in order.iter().enumerate() {
        let end = order.get(n + 1).map_or(directory.start, |item| item.0);
        let original = bytes.get(*offset..end).ok_or(DAMAGED)?;
        let record = &mut directory.records[*index];
        let local = Local::read(original, record)?;
        if remove.remove(name.as_str()) {
            if parts.contains_key(name.as_str()) {
                return Err(DAMAGED);
            }
            deleted.insert(*index);
            continue;
        }
        record.set_offset(out.len())?;
        if let Some(part) = parts.remove(name.as_str()) {
            let changed = local.rewrite(record, &part)?;
            append(&mut out, &changed, limit)?;
        } else {
            append(&mut out, original, limit)?;
        }
    }
    if !parts.is_empty() || !remove.is_empty() {
        return Err(DAMAGED);
    }
    let mut index = 0;
    directory.records.retain(|_| {
        let keep = !deleted.contains(&index);
        index += 1;
        keep
    });
    directory.finish(bytes, &mut out, limit)?;
    Ok(out)
}

fn append(out: &mut Vec<u8>, bytes: &[u8], limit: u64) -> Result<()> {
    if (out.len() as u64).saturating_add(bytes.len() as u64) > limit {
        return Err(EditRefusal::Limit);
    }
    out.extend_from_slice(bytes);
    Ok(())
}

struct Local<'a> {
    raw: &'a [u8],
    data: Range<usize>,
    descriptor: Option<(usize, usize)>,
    extra: Range<usize>,
}

impl<'a> Local<'a> {
    fn read(raw: &'a [u8], record: &Record) -> Result<Self> {
        if at32(raw, 0)? != 0x0403_4b50
            || at16(raw, 6)? != record.flags
            || at16(raw, 8)? != record.method
        {
            return Err(DAMAGED);
        }
        let name_end = 30 + usize::from(at16(raw, 26)?);
        let extra_end = name_end + usize::from(at16(raw, 28)?);
        if raw.get(30..name_end) != Some(record.name()) {
            return Err(DAMAGED);
        }
        let data_end = extra_end.checked_add(record.compressed).ok_or(DAMAGED)?;
        raw.get(extra_end..data_end).ok_or(DAMAGED)?;
        let descriptor = if record.flags & 8 == 0 {
            None
        } else {
            // The signature is optional, and the same value could be a CRC.
            // Validate all the old fields rather than guessing from that word.
            let mut candidates = [Some(data_end), None];
            if at32(raw, data_end)? == 0x0807_4b50 {
                candidates = [Some(data_end + 4), Some(data_end)];
            }
            let wide = at32(raw, 18)? == u32::MAX || at32(raw, 22)? == u32::MAX || record.big_sizes;
            let widths = if wide { [8, 4] } else { [4, 8] };
            let mut matched = None;
            for start in candidates.into_iter().flatten() {
                for width in widths {
                    if at32(raw, start) == Ok(record.crc)
                        && size_at(raw, start + 4, width) == Ok(record.compressed)
                        && size_at(raw, start + 4 + width, width) == Ok(record.uncompressed)
                    {
                        matched = Some((start, width));
                        break;
                    }
                }
                if matched.is_some() {
                    break;
                }
            }
            Some(matched.ok_or(DAMAGED)?)
        };
        Ok(Self {
            raw,
            data: extra_end..data_end,
            descriptor,
            extra: name_end..extra_end,
        })
    }

    fn rewrite(self, record: &mut Record, part: &[u8]) -> Result<Vec<u8>> {
        let mut crc = Crc::new();
        crc.update(part);
        let crc = crc.sum();
        let compressed = match record.method {
            0 => std::borrow::Cow::Borrowed(part),
            8 => {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(part).map_err(|_| DAMAGED)?;
                std::borrow::Cow::Owned(encoder.finish().map_err(|_| DAMAGED)?)
            }
            _ => return Err(EditRefusal::UnsupportedStructure),
        };
        let mut out = self.raw[..self.data.start].to_vec();
        if self.descriptor.is_none() || at32(&out, 14)? != 0 {
            put32(&mut out, 14, crc)?;
        }
        let mut zip64 = None;
        for (at, size) in [(22, part.len()), (18, compressed.len())] {
            match at32(&out, at)? {
                u32::MAX => {
                    let start = match zip64 {
                        Some(at) => at,
                        None => extra64(&out, self.extra.clone())?.start,
                    };
                    if self.descriptor.is_none() || at64(&out, start)? != 0 {
                        put64(&mut out, start, size as u64)?;
                    }
                    zip64 = Some(start + 8);
                }
                old if old != 0 || self.descriptor.is_none() => put_size(&mut out, at, size, 4)?,
                _ => {}
            }
        }
        out.extend_from_slice(&compressed);
        let mut rest = self.data.end;
        if let Some((at, width)) = self.descriptor {
            out.extend_from_slice(&self.raw[rest..at]);
            let start = out.len();
            rest = at + 4 + 2 * width;
            out.extend_from_slice(&self.raw[at..rest]);
            put32(&mut out, start, crc)?;
            put_size(&mut out, start + 4, compressed.len(), width)?;
            put_size(&mut out, start + 4 + width, part.len(), width)?;
        }
        out.extend_from_slice(&self.raw[rest..]);
        record.set_sizes(crc, compressed.len(), part.len())?;
        Ok(out)
    }
}

fn array<const N: usize>(raw: &[u8], at: usize) -> Result<[u8; N]> {
    raw.get(at..at.checked_add(N).ok_or(DAMAGED)?)
        .and_then(|b| b.try_into().ok())
        .ok_or(DAMAGED)
}

fn at16(raw: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(array(raw, at)?))
}
fn at32(raw: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(array(raw, at)?))
}
fn at64(raw: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(array(raw, at)?))
}

fn put(raw: &mut [u8], at: usize, value: &[u8]) -> Result<()> {
    raw.get_mut(at..at.checked_add(value.len()).ok_or(DAMAGED)?)
        .ok_or(DAMAGED)?
        .copy_from_slice(value);
    Ok(())
}

fn put32(raw: &mut [u8], at: usize, value: u32) -> Result<()> {
    put(raw, at, &value.to_le_bytes())
}
fn put64(raw: &mut [u8], at: usize, value: u64) -> Result<()> {
    put(raw, at, &value.to_le_bytes())
}

fn size_at(raw: &[u8], at: usize, width: usize) -> Result<usize> {
    let value = if width == 8 {
        at64(raw, at)?
    } else {
        u64::from(at32(raw, at)?)
    };
    usize::try_from(value).map_err(|_| DAMAGED)
}

fn put_size(raw: &mut [u8], at: usize, value: usize, width: usize) -> Result<()> {
    if width == 8 {
        put64(raw, at, value as u64)
    } else {
        put32(
            raw,
            at,
            u32::try_from(value).map_err(|_| EditRefusal::Limit)?,
        )
    }
}

fn extra64(raw: &[u8], extra: Range<usize>) -> Result<Range<usize>> {
    let mut at = extra.start;
    while at < extra.end {
        if extra.end - at < 4 {
            return Err(DAMAGED);
        }
        let size = usize::from(at16(raw, at + 2)?);
        let end = at + 4 + size;
        if end > extra.end {
            return Err(DAMAGED);
        }
        if at16(raw, at)? == 1 {
            return Ok(at + 4..end);
        }
        at = end;
    }
    Err(DAMAGED)
}
