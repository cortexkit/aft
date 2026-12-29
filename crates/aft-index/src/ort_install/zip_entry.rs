//! Read the one pinned library by ZIP offset. No archive path is extracted.

use std::io::{self, Read, Write};

use flate2::read::DeflateDecoder;

use super::{http::Package, invalid};

const MAX_DIRECTORY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_COMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LIBRARY_BYTES: u64 = 128 * 1024 * 1024;
const END: usize = 22;
const ZIP64_LOCATOR: usize = 20;
const TAIL: u64 = (END + 0xffff + ZIP64_LOCATOR) as u64;
const CENTRAL_HEADER: usize = 46;
const LOCAL_HEADER: u64 = 30;

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

struct Directory {
    offset: u64,
    len: u64,
    entries: u16,
}

fn directory(tail: &[u8], total: u64) -> io::Result<Directory> {
    if tail.len() >= END {
        for offset in (0..=tail.len() - END).rev() {
            let end = &tail[offset..];
            if le32(end, 0) != 0x0605_4b50 || le16(end, 20) as usize != end.len() - END {
                continue;
            }
            let entries = le16(end, 10);
            let len = u64::from(le32(end, 12));
            let start = u64::from(le32(end, 16));
            if (offset >= ZIP64_LOCATOR && le32(tail, offset - ZIP64_LOCATOR) == 0x0706_4b50)
                || entries == u16::MAX
                || len == u64::from(u32::MAX)
                || start == u64::from(u32::MAX)
            {
                return Err(invalid("ZIP64 packages are not supported"));
            }
            if le16(end, 4) != 0 || le16(end, 6) != 0 || le16(end, 8) != entries {
                return Err(invalid("multi-disk ZIP packages are not supported"));
            }
            if entries == 0
                || len < u64::from(entries) * CENTRAL_HEADER as u64
                || len > MAX_DIRECTORY_BYTES
                || start + len != total - end.len() as u64
            {
                return Err(invalid("invalid ZIP central directory bounds"));
            }
            return Ok(Directory {
                offset: start,
                len,
                entries,
            });
        }
    }
    Err(invalid("ZIP end of central directory not found"))
}

struct Entry {
    flags: u16,
    method: u16,
    compressed: u64,
    len: u64,
    offset: u64,
}

fn check_fields(extra: &[u8], flags: u16, values: &[u32]) -> io::Result<()> {
    if flags & 0x2041 != 0 {
        return Err(invalid("encrypted ZIP entries are not supported"));
    }
    if values.contains(&u32::MAX) {
        return Err(invalid("ZIP64 entries are not supported"));
    }
    let mut remaining = extra;
    while !remaining.is_empty() {
        if remaining.len() < 4 {
            return Err(invalid("invalid ZIP extra field"));
        }
        if le16(remaining, 0) == 1 {
            return Err(invalid("ZIP64 entries are not supported"));
        }
        remaining = remaining
            .get(4 + usize::from(le16(remaining, 2))..)
            .ok_or_else(|| invalid("invalid ZIP extra field"))?;
    }
    Ok(())
}

fn find_entry(mut bytes: &[u8], entries: u16, name: &[u8]) -> io::Result<Entry> {
    let mut found = None;
    for _ in 0..entries {
        if bytes.len() < CENTRAL_HEADER || le32(bytes, 0) != 0x0201_4b50 {
            return Err(invalid("invalid ZIP central directory header"));
        }
        let name_end = CENTRAL_HEADER + usize::from(le16(bytes, 28));
        let extra_end = name_end + usize::from(le16(bytes, 30));
        let next = extra_end + usize::from(le16(bytes, 32));
        if next > bytes.len() || le16(bytes, 34) != 0 {
            return Err(invalid("invalid ZIP central directory entry"));
        }
        let flags = le16(bytes, 8);
        let compressed = le32(bytes, 20);
        let len = le32(bytes, 24);
        let offset = le32(bytes, 42);
        check_fields(
            &bytes[name_end..extra_end],
            flags,
            &[compressed, len, offset],
        )?;
        if &bytes[CENTRAL_HEADER..name_end] == name {
            if found.is_some() {
                return Err(invalid("duplicate ZIP library entry"));
            }
            found = Some(Entry {
                flags,
                method: le16(bytes, 10),
                compressed: compressed.into(),
                len: len.into(),
                offset: offset.into(),
            });
        }
        bytes = &bytes[next..];
    }
    if !bytes.is_empty() {
        return Err(invalid("incorrect ZIP central directory size"));
    }
    found.ok_or_else(|| invalid("ZIP library entry not found"))
}

pub(super) async fn extract(
    package: &mut Package<'_>,
    name: &str,
    mut output: impl Write,
    check_cancel: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let name = name.as_bytes();
    let tail = package.range(None, TAIL).await?;
    let directory = directory(&tail, package.total)?;
    let central = package.range(Some(directory.offset), directory.len).await?;
    let entry = find_entry(&central, directory.entries, name)?;
    if !matches!(entry.method, 0 | 8)
        || !(1..=MAX_COMPRESSED_BYTES).contains(&entry.compressed)
        || !(1..=MAX_LIBRARY_BYTES).contains(&entry.len)
        || (entry.method == 0 && entry.compressed != entry.len)
    {
        return Err(invalid("invalid ZIP library size or compression"));
    }
    let header_end = entry.offset + LOCAL_HEADER;
    if header_end + name.len() as u64 + entry.compressed > directory.offset {
        return Err(invalid("ZIP library overlaps the central directory"));
    }
    let header = package.range(Some(entry.offset), LOCAL_HEADER).await?;
    let name_len = usize::from(le16(&header, 26));
    let meta_len = name_len + usize::from(le16(&header, 28));
    let compressed = le32(&header, 18);
    let len = le32(&header, 22);
    if le32(&header, 0) != 0x0403_4b50
        || le16(&header, 6) != entry.flags
        || le16(&header, 8) != entry.method
        || name_len != name.len()
        || (entry.flags & 8 == 0
            && (u64::from(len) != entry.len || u64::from(compressed) != entry.compressed))
        || header_end + meta_len as u64 + entry.compressed > directory.offset
    {
        return Err(invalid("invalid ZIP library header"));
    }
    let data = package
        .range(Some(header_end), meta_len as u64 + entry.compressed)
        .await?;
    if &data[..name_len] != name {
        return Err(invalid("incorrect local ZIP entry name"));
    }
    check_fields(&data[name_len..meta_len], entry.flags, &[compressed, len])?;
    let mut raw = &data[meta_len..];
    let mut inflater;
    let reader: &mut dyn Read = if entry.method == 0 {
        &mut raw
    } else {
        inflater = DeflateDecoder::new(raw);
        &mut inflater
    };
    let mut written = 0;
    let mut block = [0; 64 * 1024];
    loop {
        check_cancel()?;
        let count = reader.read(&mut block)?;
        if count == 0 {
            break;
        }
        written += count as u64;
        if written > entry.len {
            return Err(invalid("inflated ZIP library exceeds declared size"));
        }
        output.write_all(&block[..count])?;
    }
    if written != entry.len {
        return Err(invalid("short inflated ZIP library"));
    }
    Ok(())
}
