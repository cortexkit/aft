//! Raw-file byte accounting, separate from masking and terminal presentation.
use super::wire::{OutputFrame, BACKFILL_BYTES};
use std::ops::Range;

#[derive(Clone, Copy, Debug)]
enum Escape {
    Start,
    Csi,
    Osc,
    OscEsc,
    String,
    StringEsc,
    Intermediate,
}

impl Escape {
    fn byte(self, byte: u8) -> Option<Self> {
        Some(match (self, byte) {
            (Self::Start, b'[') => Self::Csi,
            (Self::Start, b']') => Self::Osc,
            (Self::Start, b'P' | b'X' | b'^' | b'_') => Self::String,
            (Self::Start | Self::Intermediate, 0x20..=0x2f) => Self::Intermediate,
            (Self::Start | Self::Intermediate, _) => return None,
            (Self::Csi, 0x40..=0x7e) => return None,
            (Self::Csi, _) => Self::Csi,
            (Self::Osc | Self::OscEsc, 7) => return None,
            (Self::OscEsc | Self::StringEsc, b'\\') => return None,
            (Self::Osc | Self::OscEsc, 27) => Self::OscEsc,
            (Self::String | Self::StringEsc, 27) => Self::StringEsc,
            (Self::Osc | Self::OscEsc, _) => Self::Osc,
            (Self::String | Self::StringEsc, _) => Self::String,
        })
    }
}

struct Plan {
    consumed: usize,
    shown: Vec<Range<usize>>,
    dropping: Option<Escape>,
}

pub struct Chunker {
    offset: u64,
    pending: Vec<u8>,
    max: usize,
    keep: bool,
    dropping: Option<Escape>,
}

impl Chunker {
    pub fn new(offset: u64, max: usize, keep: bool) -> Self {
        Self {
            offset,
            pending: Vec::new(),
            max,
            keep,
            dropping: None,
        }
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }
    pub fn read_offset(&self) -> u64 {
        self.offset + self.pending.len() as u64
    }
    pub(super) fn append(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    pub(super) fn resume_escape(&mut self, prefix: &[u8]) {
        let mut escape = self.dropping;
        for byte in prefix {
            if let Some(state) = escape {
                escape = Escape::byte(state, *byte);
            } else if *byte == 27 {
                escape = Some(Escape::Start);
            }
        }
        self.dropping = escape;
    }

    pub(super) fn withhold_to(
        &mut self,
        stream: &str,
        end: u64,
        text: &str,
    ) -> Option<OutputFrame> {
        if end <= self.offset {
            return None;
        }
        let offset = self.offset;
        self.offset = end;
        self.pending.clear();
        self.dropping = None;
        Some(OutputFrame::Chunk {
            stream: stream.into(),
            offset,
            end_offset: end,
            text: text.into(),
        })
    }

    /// The mask callback reads surrounding bytes from the task's own file. Holding
    /// back the longest exact secret prevents a growing value from leaking
    /// before the halo contains its complete spelling.
    pub(super) fn next<E>(
        &mut self,
        stream: &str,
        terminal: bool,
        longest_secret: usize,
        mut mask: impl FnMut(u64, u64) -> Result<String, E>,
    ) -> Result<Option<OutputFrame>, E> {
        let available = if terminal {
            self.pending.len()
        } else {
            self.pending.len().saturating_sub(longest_secret)
        };
        let mut budget = self.max;
        loop {
            let plan = self.plan(available, terminal, budget);
            if plan.consumed == 0 {
                return Ok(None);
            }
            let mut text = String::new();
            for range in &plan.shown {
                text.push_str(&mask(
                    self.offset + range.start as u64,
                    self.offset + range.end as u64,
                )?);
            }
            // Redaction can remove an escape terminator if it is part of a
            // secret. Do not hand a newly unterminated control sequence to a
            // terminal client; explicitly withhold that raw range instead.
            let mut escapes = Self::new(0, self.max, true);
            escapes.resume_escape(text.as_bytes());
            if escapes.dropping.is_some() {
                text = crate::bash_background::registry::SHELL_MASK_WITHHELD.into();
            }
            if text.len() > self.max && budget > 1 {
                budget = (budget / 2).max(1);
                continue;
            }
            // A single UTF-8 character or masking placeholder fits even the
            // smallest admitted chunk. Mask expansion is accounted for above.
            debug_assert!(text.len() <= self.max);
            let offset = self.offset;
            self.offset += plan.consumed as u64;
            self.pending.drain(..plan.consumed);
            self.dropping = plan.dropping;
            return Ok(Some(OutputFrame::Chunk {
                stream: stream.into(),
                offset,
                end_offset: self.offset,
                text,
            }));
        }
    }

    fn plan(&self, available: usize, terminal: bool, budget: usize) -> Plan {
        let bytes = &self.pending[..available];
        let mut at = 0;
        let mut shown = Vec::<Range<usize>>::new();
        let mut visible = 0;
        let mut dropping = self.dropping;
        while at < bytes.len() {
            if let Some(mut escape) = dropping {
                while at < bytes.len() {
                    let next = escape.byte(bytes[at]);
                    at += 1;
                    match next {
                        Some(next) => escape = next,
                        None => {
                            dropping = None;
                            break;
                        }
                    }
                }
                if dropping.is_some() {
                    dropping = Some(escape);
                }
                continue;
            }
            let start = at;
            let (end, display) = if bytes[at] == 27 {
                let mut escape = Some(Escape::Start);
                let mut end = at + 1;
                while end < bytes.len() && escape.is_some() {
                    escape = escape.unwrap().byte(bytes[end]);
                    end += 1;
                }
                if escape.is_some() && end - start <= self.max && !terminal {
                    break;
                }
                let display = self.keep && escape.is_none() && end - start <= self.max;
                if escape.is_some() && !terminal {
                    dropping = escape;
                }
                (end, display)
            } else {
                let width = match bytes[at] {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 1,
                };
                if at + width > bytes.len() && !terminal {
                    break;
                }
                let end = (at + width).min(bytes.len());
                let end = if std::str::from_utf8(&bytes[at..end]).is_ok() {
                    end
                } else {
                    at + 1
                };
                (end, true)
            };
            if display {
                if visible > 0 && visible + end - start > budget {
                    break;
                }
                visible += end - start;
                if let Some(last) = shown.last_mut().filter(|last| last.end == start) {
                    last.end = end;
                } else {
                    shown.push(start..end);
                }
            }
            at = end;
            if visible >= budget {
                break;
            }
        }
        Plan {
            consumed: at,
            shown,
            dropping,
        }
    }
}

pub fn backfill_start(length: u64, from: Option<u64>) -> u64 {
    from.unwrap_or_else(|| length.saturating_sub(BACKFILL_BYTES))
        .min(length)
}
