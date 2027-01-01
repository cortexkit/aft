use super::*;

pub(super) struct Directory {
    pub(super) records: Vec<Record>,
    pub(super) start: usize,
    records_end: usize,
    eocd: usize,
    zip64: Option<(usize, usize)>,
}

impl Directory {
    pub(super) fn read(raw: &[u8]) -> Result<Self> {
        let last = raw.len().checked_sub(22).ok_or(DAMAGED)?;
        let first = last.saturating_sub(u16::MAX as usize);
        let eocd = (first..=last)
            .rev()
            .find(|&at| {
                at32(raw, at) == Ok(0x0605_4b50) && at16(raw, at + 20) == Ok((last - at) as u16)
            })
            .ok_or(DAMAGED)?;
        if at32(raw, eocd + 4)? != 0 {
            return Err(DAMAGED);
        }
        let locator = eocd
            .checked_sub(20)
            .filter(|at| at32(raw, *at) == Ok(0x0706_4b50));
        let (start, size, count, footer, zip64) = if let Some(locator) = locator {
            if at32(raw, locator + 4)? != 0 || at32(raw, locator + 16)? != 1 {
                return Err(DAMAGED);
            }
            let end = size_at(raw, locator + 8, 8)?;
            if end > locator
                || locator - end < 56
                || at32(raw, end)? != 0x0606_4b50
                || size_at(raw, end + 4, 8)? != locator - end - 12
                || at64(raw, end + 16)? != 0
                || at64(raw, end + 24)? != at64(raw, end + 32)?
            {
                return Err(DAMAGED);
            }
            (
                size_at(raw, end + 48, 8)?,
                size_at(raw, end + 40, 8)?,
                size_at(raw, end + 32, 8)?,
                end,
                Some((end, locator)),
            )
        } else {
            let count = at16(raw, eocd + 10)?;
            if count != at16(raw, eocd + 8)? {
                return Err(DAMAGED);
            }
            (
                size_at(raw, eocd + 16, 4)?,
                size_at(raw, eocd + 12, 4)?,
                usize::from(count),
                eocd,
                None,
            )
        };
        if start.checked_add(size) != Some(footer) || count > size / 46 {
            return Err(DAMAGED);
        }
        let mut records = Vec::with_capacity(count);
        let mut at = start;
        for _ in 0..count {
            let record = Record::read(raw.get(at..footer).ok_or(DAMAGED)?)?;
            at += record.raw.len();
            records.push(record);
        }
        // A central-directory signature would be invalidated by new offsets.
        if at < footer {
            return Err(if at32(raw, at) == Ok(0x0505_4b50) {
                EditRefusal::Signed
            } else {
                DAMAGED
            });
        }
        Ok(Self {
            records,
            start,
            records_end: at,
            eocd,
            zip64,
        })
    }

    pub(super) fn finish(self, original: &[u8], out: &mut Vec<u8>, limit: u64) -> Result<()> {
        let start = out.len();
        let count = self.records.len();
        for record in self.records {
            append(out, &record.raw, limit)?;
        }
        let footer_at = out.len();
        let size = footer_at - start;
        append(out, &original[self.records_end..], limit)?;
        if let Some((zip64, locator)) = self.zip64 {
            let at = footer_at + (zip64 - self.records_end);
            put_size(out, at + 24, count, 8)?;
            put_size(out, at + 32, count, 8)?;
            put_size(out, at + 40, size, 8)?;
            put_size(out, at + 48, start, 8)?;
            put_size(out, footer_at + (locator - self.records_end) + 8, at, 8)?;
        }
        let eocd = footer_at + (self.eocd - self.records_end);
        for at in [eocd + 8, eocd + 10] {
            if self.zip64.is_none() || at16(out, at)? != u16::MAX {
                let count = u16::try_from(count).map_err(|_| EditRefusal::Limit)?;
                put(out, at, &count.to_le_bytes())?;
            }
        }
        for (at, value) in [(eocd + 12, size), (eocd + 16, start)] {
            if at32(out, at)? != u32::MAX {
                put_size(out, at, value, 4)?;
            }
        }
        Ok(())
    }
}

pub(super) struct Record {
    raw: Vec<u8>,
    name_end: usize,
    pub(super) local: usize,
    pub(super) method: u16,
    pub(super) flags: u16,
    pub(super) crc: u32,
    pub(super) compressed: usize,
    pub(super) uncompressed: usize,
    pub(super) big_sizes: bool,
    size_fields: [(usize, usize); 2],
    local_field: (usize, usize),
}

impl Record {
    fn read(raw: &[u8]) -> Result<Self> {
        if at32(raw, 0)? != 0x0201_4b50 || at16(raw, 34)? != 0 {
            return Err(DAMAGED);
        }
        let name_end = 46 + usize::from(at16(raw, 28)?);
        let extra_end = name_end + usize::from(at16(raw, 30)?);
        let end = extra_end + usize::from(at16(raw, 32)?);
        let raw = raw.get(..end).ok_or(DAMAGED)?;
        let mut wide = None;
        let mut position = |at| {
            if at32(raw, at)? != u32::MAX {
                return Ok((at, 4));
            }
            let mut range = match wide.take() {
                Some(range) => range,
                None => extra64(raw, name_end..extra_end)?,
            };
            if range.len() < 8 {
                return Err(DAMAGED);
            }
            let start = range.start;
            range.start += 8;
            wide = Some(range);
            Ok((start, 8))
        };
        let (u, uw) = position(24)?;
        let (c, cw) = position(20)?;
        let (l, lw) = position(42)?;
        Ok(Self {
            raw: raw.to_vec(),
            name_end,
            local: size_at(raw, l, lw)?,
            method: at16(raw, 10)?,
            flags: at16(raw, 8)?,
            crc: at32(raw, 16)?,
            compressed: size_at(raw, c, cw)?,
            uncompressed: size_at(raw, u, uw)?,
            big_sizes: uw == 8 || cw == 8,
            size_fields: [(c, cw), (u, uw)],
            local_field: (l, lw),
        })
    }

    pub(super) fn name(&self) -> &[u8] {
        &self.raw[46..self.name_end]
    }

    pub(super) fn set_offset(&mut self, next: usize) -> Result<()> {
        put_size(&mut self.raw, self.local_field.0, next, self.local_field.1)
    }

    pub(super) fn set_sizes(
        &mut self,
        crc: u32,
        compressed: usize,
        uncompressed: usize,
    ) -> Result<()> {
        put32(&mut self.raw, 16, crc)?;
        for ((at, width), value) in self.size_fields.into_iter().zip([compressed, uncompressed]) {
            put_size(&mut self.raw, at, value, width)?;
        }
        Ok(())
    }
}
