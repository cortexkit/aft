use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::sync::Arc;

use super::{
    budget, damaged, dense_cap, number, DocumentError, Limits, Point, VisualCell, VisualSheet,
};

pub(super) fn read(
    compound: &mut cfb::CompoundFile<Cursor<&[u8]>>,
    limits: &Limits,
) -> Result<Vec<VisualSheet>, DocumentError> {
    let name = if compound.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    let mut stream = compound.open_stream(name).map_err(|_| damaged())?;
    let mut bytes = Vec::new();
    let len = stream.len();
    stream
        .by_ref()
        .take(len)
        .read_to_end(&mut bytes)
        .map_err(|_| damaged())?;
    if bytes.len() as u64 != len {
        return Err(damaged());
    }
    let mut tabs = Vec::new();
    let mut unique = HashSet::new();
    let mut formats = HashMap::new();
    let mut xfs = Vec::new();
    let mut globals = Records(&bytes);
    let mut biff8 = false;
    while let Some((kind, data)) = globals.next()? {
        match kind {
            0x0809 => biff8 = short(data, 0) == Some(0x0600),
            // A FilePass record declares a workbook that needs a password.
            0x002f => return Err(DocumentError::Protected),
            0x0085 => {
                let offset = long(data, 0).ok_or_else(damaged)? as usize;
                if offset >= bytes.len() || !unique.insert(offset) {
                    return Err(damaged());
                }
                tabs.push(offset);
            }
            0x00e0 => xfs.push(short(data, 2).ok_or_else(damaged)?),
            0x041e if biff8 => {
                let id = short(data, 0).ok_or_else(damaged)?;
                if let Some(code) = format_code(data) {
                    formats.insert(id, Arc::<str>::from(code));
                }
            }
            0x000a => break,
            _ => {}
        }
    }
    let globals_end = bytes.len() - globals.0.len();
    let mut order = tabs.clone();
    order.sort_unstable();
    order.push(bytes.len());
    let ends: HashMap<_, _> = order.windows(2).map(|w| (w[0], w[1])).collect();
    let xfs: Vec<_> = xfs
        .into_iter()
        .map(|id| {
            formats
                .get(&id)
                .cloned()
                .or_else(|| number::builtin(u32::from(id)).map(Arc::from))
        })
        .collect();
    let mut available = dense_cap(limits.unpacked_bytes);
    tabs.into_iter()
        .map(|start| {
            if start < globals_end {
                return Err(damaged());
            }
            let end = ends.get(&start).copied().ok_or_else(damaged)?;
            let visual = scan(
                &bytes[start..end],
                &xfs,
                &mut available,
                limits.unpacked_bytes,
            )?;
            Ok(visual)
        })
        .collect()
}

fn scan(
    bytes: &[u8],
    xfs: &[Option<Arc<str>>],
    available: &mut usize,
    limit: u64,
) -> Result<VisualSheet, DocumentError> {
    let mut records = Records(bytes);
    let mut visual = VisualSheet::default();
    let mut depth = 0usize;
    let mut objects = HashMap::<u16, String>::new();
    let mut comments = Vec::<(Point, u16)>::new();
    let mut current_object = None;
    while let Some((kind, data)) = records.next()? {
        match kind {
            0x0809 => depth += 1,
            0x000a => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            _ if depth > 1 => {}
            0x0203 | 0x027e | 0x0006 => {
                let point = cell_point(data, 0, 2).ok_or_else(damaged)?;
                put_format(&mut visual, point, short(data, 4), xfs, available, limit)?;
            }
            0x00bd => {
                let (r, c) = cell_point(data, 0, 2).ok_or_else(damaged)?;
                let chunk = data
                    .get(4..data.len().saturating_sub(2))
                    .ok_or_else(damaged)?;
                if chunk.len() % 6 != 0 {
                    return Err(damaged());
                }
                for (offset, record) in chunk.chunks_exact(6).enumerate() {
                    put_format(
                        &mut visual,
                        (r, c + offset as u32),
                        short(record, 0),
                        xfs,
                        available,
                        limit,
                    )?;
                }
            }
            // OBJ starts with ftCmo: the object type and id also associate note
            // text with the cell in the later NOTE record.
            0x005d if short(data, 0) == Some(0x0015) => {
                current_object = None;
                match short(data, 4) {
                    Some(0x0005) => visual.charts += 1,
                    Some(0x0008) => visual.pictures += 1,
                    Some(0x0019) => current_object = short(data, 6),
                    _ => {}
                }
            }
            0x01b6 if current_object.is_some() => {
                if let Some(count) = short(data, 10).map(usize::from).filter(|n| *n != 0) {
                    if let Some((0x003c, data)) = records.peek()? {
                        if let Some(text) = unicode(data, count) {
                            records.next()?;
                            objects.insert(current_object.take().ok_or_else(damaged)?, text);
                        }
                    }
                }
            }
            0x001c => {
                if let (Some(pos), Some(id)) = (cell_point(data, 0, 2), short(data, 6)) {
                    comments.push((pos, id));
                }
            }
            0x01b8 => {
                if let (Some(pos), Some(url)) = (cell_point(data, 0, 4), hyperlink(data)) {
                    slot(&mut visual, pos, available, limit)?.link = Some(url);
                }
            }
            _ => {}
        }
    }
    for (pos, id) in comments {
        if let Some(comment) = objects.remove(&id) {
            slot(&mut visual, pos, available, limit)?.comment = Some(comment);
        }
    }
    Ok(visual)
}

fn slot<'a>(
    visual: &'a mut VisualSheet,
    pos: Point,
    available: &mut usize,
    limit: u64,
) -> Result<&'a mut VisualCell, DocumentError> {
    let cell = match visual.notes.entry(pos) {
        std::collections::btree_map::Entry::Vacant(slot) => {
            *available = available.checked_sub(1).ok_or_else(|| budget(limit))?;
            slot.insert(Arc::default())
        }
        std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
    };
    Arc::get_mut(cell).ok_or_else(damaged)
}

fn put_format(
    visual: &mut VisualSheet,
    pos: Point,
    index: Option<u16>,
    xfs: &[Option<Arc<str>>],
    available: &mut usize,
    limit: u64,
) -> Result<(), DocumentError> {
    if let Some(code) = index
        .and_then(|i| xfs.get(usize::from(i)))
        .and_then(Option::as_ref)
    {
        slot(visual, pos, available, limit)?.format = Some(Arc::clone(code));
    }
    Ok(())
}

fn short(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn long(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn cell_point(data: &[u8], row: usize, col: usize) -> Option<Point> {
    Some((u32::from(short(data, row)?), u32::from(short(data, col)?)))
}

fn format_code(data: &[u8]) -> Option<String> {
    unicode(data.get(4..)?, short(data, 2)?.into())
}

fn unicode(buf: &[u8], chars: usize) -> Option<String> {
    let (flags, bytes) = buf.split_first()?;
    if flags & 1 == 0 {
        Some(
            bytes
                .get(..chars)?
                .iter()
                .copied()
                .map(char::from)
                .collect(),
        )
    } else {
        utf16(bytes.get(..chars.checked_mul(2)?)?)
    }
}

fn utf16(bytes: &[u8]) -> Option<String> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let code_units = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    Some(
        char::decode_utf16(code_units.take_while(|unit| *unit != 0))
            .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    )
}

struct Records<'a>(&'a [u8]);

impl<'a> Records<'a> {
    fn peek(&self) -> Result<Option<(u16, &'a [u8])>, DocumentError> {
        Records(self.0).next()
    }

    fn next(&mut self) -> Result<Option<(u16, &'a [u8])>, DocumentError> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let kind = short(self.0, 0).ok_or_else(damaged)?;
        let length = usize::from(short(self.0, 2).ok_or_else(damaged)?);
        let (data, rest) = self
            .0
            .get(4..)
            .and_then(|bytes| bytes.split_at_checked(length))
            .ok_or_else(damaged)?;
        self.0 = rest;
        Ok(Some((kind, data)))
    }
}

fn hyperlink(record: &[u8]) -> Option<String> {
    // HLink's cell range and class id precede a Hyperlink Object stream.
    let flags = long(record, 28)?;
    let mut data = record.get(32..)?;
    if flags & 0x10 != 0 {
        hlink_string(&mut data)?;
    }
    if flags & 0x80 != 0 {
        hlink_string(&mut data)?;
    }
    let mut target = if flags & 0x101 == 0x101 {
        hlink_string(&mut data)?
    } else if flags & 1 != 0 {
        // URL moniker. File monikers store paths in a different layout.
        let (moniker, rest) = data.split_at_checked(16)?;
        if moniker
            != [
                0xe0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9,
                0x0b,
            ]
        {
            return None;
        }
        let bytes = long(rest, 0)? as usize;
        let (url, rest) = rest.get(4..)?.split_at_checked(bytes)?;
        data = rest;
        utf16(url)?
    } else {
        String::new()
    };
    if flags & 8 != 0 {
        if !target.is_empty() {
            target.push('#');
        }
        target.push_str(&hlink_string(&mut data)?);
    }
    (!target.is_empty()).then_some(target)
}

fn hlink_string(data: &mut &[u8]) -> Option<String> {
    let bytes = (long(data, 0)? as usize).checked_mul(2)?;
    let (string, rest) = data.get(4..)?.split_at_checked(bytes)?;
    *data = rest;
    utf16(string)
}
