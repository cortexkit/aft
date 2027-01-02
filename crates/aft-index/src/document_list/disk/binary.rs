use std::io;
use std::path::Path;

use aft_base::native_stat::NativeStat;
use aft_documents::list_storage::MAX_BYTES;
use aft_documents::passages::Totals;
use aft_documents::Format;

use super::super::{
    relative_path, trigrams, DocumentFilter, DocumentIdentity, DocumentList, Entry,
};
use super::fields;

// Integer fields are little endian. The count and path-block size are followed
// by fixed records, concatenated paths, then failure descriptions. The paths
// and descriptions are each ordered and packed without gaps or overlap.
const HEADER: usize = 8;
const PATH_AT: usize = 0;
const PATH_LEN: usize = 4;
const FAILURE_ARG: usize = 8;
const OBSERVED: usize = 16;
const SIZE: usize = 32;
const MODIFIED: usize = 40;
const CHANGED: usize = 56;
const FILE_ID: usize = 72;
const MODE: usize = 104;
const VERSION: usize = 108;
const CONTENT: usize = 112;
const PASSAGES: usize = 128;
const WORDS: usize = 136;
const FILE_KIND: usize = 144;
const FLAGS: usize = 145;
const FORMAT: usize = 146;
const FAILURE: usize = 147;
const FILTER: usize = 148;
const RECORD: usize = FILTER + trigrams::BYTES;

const REUSABLE: u8 = 1;
const HAS_CONTENT: u8 = 2;
const HAS_FILTER: u8 = 4;
const HAS_TOTALS: u8 = 8;
const INCOMPLETE: u8 = 16;

pub(super) struct Binary {
    bytes: Vec<u8>,
    paths_at: usize,
    descriptions_at: usize,
    #[cfg(test)]
    pub(super) decoded: std::sync::atomic::AtomicUsize,
}

impl Binary {
    pub(super) fn parse(bytes: Vec<u8>, max_count: usize) -> Option<Self> {
        let count = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        if count > max_count {
            return None;
        }
        let path_bytes = u32::from_le_bytes(bytes.get(4..HEADER)?.try_into().ok()?) as usize;
        let paths_at = HEADER.checked_add(count.checked_mul(RECORD)?)?;
        let descriptions_at = paths_at.checked_add(path_bytes)?;
        if descriptions_at > bytes.len() {
            return None;
        }
        let table = Self {
            bytes,
            paths_at,
            descriptions_at,
            #[cfg(test)]
            decoded: Default::default(),
        };
        let mut path_cursor = 0;
        let mut description_cursor = 0;
        let mut previous = None;
        for record in table.records() {
            let (at, length) = record.path_range();
            if at != path_cursor || length == 0 {
                return None;
            }
            let path = record.path()?;
            path_cursor = at.checked_add(length)?;
            if !relative_path(path)
                || path.as_os_str().as_encoded_bytes().contains(&0)
                || previous.is_some_and(|previous| previous >= path)
            {
                return None;
            }
            previous = Some(path);
            record.validate(&mut description_cursor)?;
        }
        (path_cursor == path_bytes && description_cursor == table.bytes.len() - descriptions_at)
            .then_some(table)
    }

    pub(super) fn len(&self) -> usize {
        (self.paths_at - HEADER) / RECORD
    }

    fn record<'a>(&'a self, bytes: &'a [u8]) -> Record<'a> {
        Record {
            bytes,
            paths: &self.bytes[self.paths_at..self.descriptions_at],
            descriptions: &self.bytes[self.descriptions_at..],
            #[cfg(test)]
            decoded: &self.decoded,
        }
    }

    pub(super) fn records(&self) -> impl Iterator<Item = Record<'_>> + Clone {
        self.bytes[HEADER..self.paths_at]
            .chunks_exact(RECORD)
            .map(|bytes| self.record(bytes))
    }

    pub(super) fn entry(&self, wanted: &Path) -> Option<Record<'_>> {
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let mid = low + (high - low) / 2;
            let offset = HEADER + mid * RECORD;
            let record = self.record(&self.bytes[offset..offset + RECORD]);
            match record.path()?.cmp(wanted) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(record),
            }
        }
        None
    }

    pub(super) fn with_updates<'a>(
        &'a self,
        updates: &'a DocumentList,
        limit: usize,
    ) -> impl Iterator<Item = Row<'a>> + Clone {
        use std::cmp::Ordering::*;

        let mut existing = self.records().peekable();
        let mut changed = updates.entries.iter().peekable();
        let mut room = limit.saturating_sub(self.len());
        std::iter::from_fn(move || loop {
            let order = match (existing.peek(), changed.peek()) {
                (Some(old), Some((new, _))) => old.path().expect("validated path").cmp(new),
                (None, Some(_)) => Greater,
                (Some(_), None) => Less,
                (None, None) => return None,
            };
            match order {
                Less => return existing.next().map(Row::Saved),
                Equal => {
                    existing.next();
                    return changed.next().map(|(path, entry)| Row::Owned(path, entry));
                }
                Greater => {
                    let (path, entry) = changed.next()?;
                    if room != 0 {
                        room -= 1;
                        return Some(Row::Owned(path, entry));
                    }
                }
            }
        })
    }
}

fn failure(entry: &Entry) -> Option<&aft_documents::DocumentError> {
    match &entry.identity {
        DocumentIdentity::Document { failure, .. } => failure.as_ref(),
        DocumentIdentity::NotDocument => None,
    }
}

fn oversized() -> io::Error {
    io::Error::other("document list exceeds its storage limit")
}

#[derive(Clone, Copy)]
pub(super) enum Row<'a> {
    Saved(Record<'a>),
    Owned(&'a Path, &'a Entry),
}

impl<'a> Row<'a> {
    fn path(self) -> &'a Path {
        match self {
            Self::Saved(record) => record.path().expect("validated path"),
            Self::Owned(path, _) => path,
        }
    }

    fn description(self) -> &'a [u8] {
        match self {
            Self::Saved(record) if matches!(record.bytes[FAILURE], 2 | 5) => {
                let (at, length) =
                    fields::error_text_range(u64::from_le_bytes(record.field(FAILURE_ARG)));
                &record.descriptions[at..at + length]
            }
            Self::Saved(_) => &[],
            Self::Owned(_, entry) => fields::failure_text(failure(entry)).as_bytes(),
        }
    }

    fn write(
        self,
        bytes: &mut [u8],
        path_at: u32,
        length: u32,
        description_at: u32,
    ) -> io::Result<()> {
        match self {
            Self::Saved(record) => {
                bytes.copy_from_slice(record.bytes);
                put(bytes, PATH_AT, &path_at.to_le_bytes());
                if matches!(record.bytes[FAILURE], 2 | 5) {
                    put(bytes, FAILURE_ARG, &description_at.to_le_bytes());
                }
                Ok(())
            }
            Self::Owned(_, entry) => write_record(bytes, entry, path_at, length, description_at),
        }
    }
}

pub(super) fn encode<'a>(
    rows: impl Iterator<Item = Row<'a>> + Clone,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    let (count, path_bytes, descriptions) = rows.clone().try_fold(
        (0usize, 0usize, 0usize),
        |(count, paths, descriptions), row| {
            let path = row.path();
            let path = path
                .to_str()
                .ok_or_else(|| io::Error::other("document list path is not UTF-8"))?;
            Ok::<_, io::Error>((
                count.checked_add(1).ok_or_else(oversized)?,
                paths.checked_add(path.len()).ok_or_else(oversized)?,
                descriptions
                    .checked_add(row.description().len())
                    .ok_or_else(oversized)?,
            ))
        },
    )?;
    let records_at = out.len().checked_add(HEADER).ok_or_else(oversized)?;
    let paths_at = records_at
        .checked_add(count.checked_mul(RECORD).ok_or_else(oversized)?)
        .ok_or_else(oversized)?;
    let descriptions_at = paths_at.checked_add(path_bytes).ok_or_else(oversized)?;
    let end = descriptions_at
        .checked_add(descriptions)
        .ok_or_else(oversized)?;
    if end as u64 > MAX_BYTES {
        return Err(oversized());
    }
    out.try_reserve_exact(end - out.len())
        .map_err(io::Error::other)?;
    out.extend_from_slice(
        &u32::try_from(count)
            .map_err(io::Error::other)?
            .to_le_bytes(),
    );
    out.extend_from_slice(&(path_bytes as u32).to_le_bytes());
    out.resize(end, 0);

    let mut path_cursor = 0;
    let mut description_cursor = 0;
    for (index, row) in rows.enumerate() {
        let path = row.path().as_os_str().as_encoded_bytes();
        let text = row.description();
        let record_at = records_at + index * RECORD;
        row.write(
            &mut out[record_at..record_at + RECORD],
            path_cursor as u32,
            path.len() as u32,
            description_cursor as u32,
        )?;
        let path_at = paths_at + path_cursor;
        out[path_at..path_at + path.len()].copy_from_slice(path);
        path_cursor += path.len();
        let at = descriptions_at + description_cursor;
        out[at..at + text.len()].copy_from_slice(text);
        description_cursor += text.len();
    }
    Ok(())
}

fn put(record: &mut [u8], at: usize, bytes: &[u8]) {
    record[at..at + bytes.len()].copy_from_slice(bytes);
}

fn write_record(
    record: &mut [u8],
    entry: &Entry,
    path: u32,
    length: u32,
    description: u32,
) -> io::Result<()> {
    let stat = &entry.stamp;
    put(record, PATH_AT, &path.to_le_bytes());
    put(record, PATH_LEN, &length.to_le_bytes());
    put(record, OBSERVED, &entry.observed_ns.to_le_bytes());
    put(record, SIZE, &stat.size.to_le_bytes());
    put(record, MODIFIED, &stat.modified_ns.to_le_bytes());
    put(record, CHANGED, &stat.changed_ns.to_le_bytes());
    put(record, MODE, &stat.mode.to_le_bytes());
    let kind = fields::write_stamp_identity(stat, &mut record[FILE_ID..MODE]);
    record[FILE_KIND] = kind;
    if stat.reuse_supported {
        record[FLAGS] |= REUSABLE;
    }
    if let DocumentIdentity::Document {
        format,
        version,
        content,
        failure,
        trigrams,
        leaves_out_words,
        passage_totals,
    } = &entry.identity
    {
        record[FORMAT] = fields::format_tag(*format)
            .ok_or_else(|| io::Error::other("invalid document format"))?;
        put(record, VERSION, &version.to_le_bytes());
        let (tag, arg) = fields::failure_tag(failure.as_ref(), description);
        record[FAILURE] = tag;
        put(record, FAILURE_ARG, &arg.to_le_bytes());
        if let Some(content) = content {
            record[FLAGS] |= HAS_CONTENT;
            put(record, CONTENT, content);
        }
        if let Some(trigrams) = trigrams {
            record[FLAGS] |= HAS_FILTER;
            trigrams::decode_hex(trigrams, &mut record[FILTER..])
                .ok_or_else(|| io::Error::other("invalid document filter"))?;
        }
        if let Some(totals) = passage_totals {
            record[FLAGS] |= HAS_TOTALS;
            put(record, PASSAGES, &(totals.passages as u64).to_le_bytes());
            put(record, WORDS, &(totals.words as u64).to_le_bytes());
        }
        if *leaves_out_words {
            record[FLAGS] |= INCOMPLETE;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Record<'a> {
    bytes: &'a [u8],
    paths: &'a [u8],
    descriptions: &'a [u8],
    #[cfg(test)]
    decoded: &'a std::sync::atomic::AtomicUsize,
}

impl<'a> Record<'a> {
    fn field<const N: usize>(self, at: usize) -> [u8; N] {
        // A record always comes from one complete fixed-width slice.
        self.bytes[at..at + N].try_into().unwrap()
    }

    fn path_range(self) -> (usize, usize) {
        (
            u32::from_le_bytes(self.field(PATH_AT)) as usize,
            u32::from_le_bytes(self.field(PATH_LEN)) as usize,
        )
    }

    pub(super) fn path(self) -> Option<&'a Path> {
        let (at, length) = self.path_range();
        let path = self.paths.get(at..at.checked_add(length)?)?;
        Some(Path::new(std::str::from_utf8(path).ok()?))
    }

    fn has(self, flag: u8) -> bool {
        self.bytes[FLAGS] & flag != 0
    }

    fn format(self) -> Option<Format> {
        fields::format(self.bytes[FORMAT])
    }

    fn version(self) -> u32 {
        u32::from_le_bytes(self.field(VERSION))
    }

    fn totals(self) -> Option<Totals> {
        self.has(HAS_TOTALS)
            .then(|| {
                Some(Totals {
                    passages: usize::try_from(u64::from_le_bytes(self.field(PASSAGES))).ok()?,
                    words: usize::try_from(u64::from_le_bytes(self.field(WORDS))).ok()?,
                })
            })
            .flatten()
    }

    fn raw_filter(self) -> Option<&'a [u8; trigrams::BYTES]> {
        self.has(HAS_FILTER)
            .then(|| self.bytes[FILTER..].try_into().unwrap())
    }

    fn validate(self, description_cursor: &mut usize) -> Option<()> {
        if self.bytes[FILE_KIND] > 4 || self.bytes[FLAGS] & !31 != 0 {
            return None;
        }
        let flag = self.bytes[FORMAT];
        if flag == 0 {
            if self.bytes[FLAGS] & !REUSABLE != 0 || self.bytes[FAILURE] != 0 || self.version() != 0
            {
                return None;
            }
        } else {
            self.format()?;
        }
        if self.has(HAS_TOTALS) {
            self.totals()?;
        }
        fields::valid_failure(
            self.bytes[FAILURE],
            u64::from_le_bytes(self.field(FAILURE_ARG)),
            self.descriptions,
            description_cursor,
        )
    }

    fn stamp(self) -> NativeStat {
        NativeStat {
            identity: fields::stamp_identity(self.bytes[FILE_KIND], self.field(FILE_ID))
                .expect("validated file identity"),
            size: u64::from_le_bytes(self.field(SIZE)),
            modified_ns: i128::from_le_bytes(self.field(MODIFIED)),
            changed_ns: i128::from_le_bytes(self.field(CHANGED)),
            mode: u32::from_le_bytes(self.field(MODE)),
            reuse_supported: self.has(REUSABLE),
        }
    }

    fn observed(self) -> u128 {
        u128::from_le_bytes(self.field(OBSERVED))
    }

    pub(crate) fn matches(self, stamp: &NativeStat) -> bool {
        self.format()
            .is_none_or(|format| format.version() == self.version())
            && self.stamp().reusable(stamp, self.observed())
    }

    pub(crate) fn filter(self) -> DocumentFilter<'a> {
        DocumentFilter {
            trigrams: self.raw_filter().map(trigrams::Filter::Raw),
            totals: self.totals(),
        }
    }

    pub(crate) fn complete_filter(self) -> Option<DocumentFilter<'a>> {
        (self.has(HAS_FILTER)
            && !self.incomplete()
            && self.bytes[FAILURE] == 0
            && self
                .format()
                .is_some_and(|format| format.version() == self.version()))
        .then(|| self.filter())
    }

    pub(crate) fn incomplete(self) -> bool {
        self.has(INCOMPLETE)
    }

    fn content(self) -> Option<(Format, [u8; 16])> {
        Some((
            self.format()?,
            self.has(HAS_CONTENT).then(|| self.field(CONTENT))?,
        ))
    }

    pub(crate) fn scan_summary(self, cache: &Path) -> Option<aft_documents::ScanSummary> {
        let (format, content) = self.content()?;
        if !self.incomplete() || !format.supports_scans() {
            return None;
        }
        aft_documents::DocumentReader::global().scan_summary(
            cache,
            format,
            DocumentIdentity::content_key(content),
        )
    }

    pub(crate) fn might_have_scans(self) -> bool {
        self.incomplete()
            && self.bytes[FAILURE] == 0
            && self
                .content()
                .is_some_and(|(format, _)| format.supports_scans())
    }

    pub(crate) fn identity(self, include_filter: bool) -> DocumentIdentity {
        #[cfg(test)]
        self.decoded
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(format) = self.format() else {
            return DocumentIdentity::NotDocument;
        };
        DocumentIdentity::Document {
            format,
            version: self.version(),
            content: self.content().map(|(_, key)| key),
            failure: fields::failure(
                self.bytes[FAILURE],
                u64::from_le_bytes(self.field(FAILURE_ARG)),
                self.descriptions,
            ),
            trigrams: include_filter
                .then(|| self.raw_filter().map(|raw| trigrams::to_hex(raw)))
                .flatten(),
            leaves_out_words: self.incomplete(),
            passage_totals: self.totals(),
        }
    }

    pub(super) fn owned(self) -> Entry {
        Entry {
            stamp: self.stamp(),
            observed_ns: self.observed(),
            identity: self.identity(true),
        }
    }
}
