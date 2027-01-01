//! Shared machinery for edits that never open or write a file.

pub(crate) mod diff;
pub(crate) mod xml;
pub(crate) mod zip;

use std::ffi::{OsStr, OsString};
use std::fmt;

use aft_base::line_changes::LineChange;
use serde::{Deserialize, Serialize};

use crate::{DocumentError, DocumentText, Format, GapKind, Limits};

pub(crate) const MAX_AUTHOR_BYTES: usize = 4096;

/// Attribution supplied by the caller when Word's Track Changes is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditAuthor<'a> {
    pub name: &'a str,
    /// Word's local wall-clock time, written like `2026-12-31T22:30:00Z`.
    pub date: &'a str,
}

impl EditAuthor<'_> {
    pub(crate) fn fits_transport(self) -> bool {
        self.name.len().saturating_add(self.date.len()) <= MAX_AUTHOR_BYTES
    }
}

/// The complete text shown by the reader, and the complete text wanted in its place.
#[derive(Clone, Copy)]
pub struct EditRequest<'a> {
    pub old: &'a str,
    pub new: &'a str,
    pub author: Option<EditAuthor<'a>>,
    pub changes: Option<&'a [LineChange]>,
}

impl<'a> EditRequest<'a> {
    pub fn new(old: &'a str, new: &'a str) -> Self {
        Self {
            old,
            new,
            author: None,
            changes: None,
        }
    }

    pub fn with_author(mut self, author: EditAuthor<'a>) -> Self {
        self.author = Some(author);
        self
    }

    pub fn with_line_changes(mut self, changes: &'a [LineChange]) -> Self {
        self.changes = Some(changes);
        self
    }
}

/// A replacement ready for the caller to save, and its actual reading.
#[derive(Debug)]
pub struct EditedDocument {
    pub bytes: Vec<u8>,
    pub text: DocumentText,
    pub notes: Vec<EditNote>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditNote {
    ListNumbersChanged {
        count: usize,
    },
    NoteNumbersChanged {
        count: usize,
    },
    CellChanged {
        cell: String,
        old: String,
        new: String,
        stored: String,
    },
    MoreCellsChanged {
        count: usize,
    },
    FormulasRecalculated {
        count: usize,
    },
}

impl fmt::Display for EditNote {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ListNumbersChanged { count: 1 } => {
                out.write_str("The number of a later list item changed.")
            }
            Self::NoteNumbersChanged { count: 1 } => {
                out.write_str("The number of a later note changed.")
            }
            Self::ListNumbersChanged { count } => {
                write!(out, "The numbers of {count} later list items changed.")
            }
            Self::NoteNumbersChanged { count } => {
                write!(out, "The numbers of {count} later notes changed.")
            }
            Self::CellChanged {
                cell,
                old,
                new,
                stored,
            } => {
                write!(out, "{cell}: {old} → {new} ({stored})")
            }
            Self::MoreCellsChanged { count } => write!(out, "and {count} more"),
            Self::FormulasRecalculated { count: 1 } => {
                out.write_str("1 formula is calculated when Excel opens the file.")
            }
            Self::FormulasRecalculated { count } => {
                write!(
                    out,
                    "{count} formulas are calculated when Excel opens the file."
                )
            }
        }
    }
}

/// Why no replacement was produced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditRefusal {
    ReadOnlyFormat,
    Signed,
    Encrypted,
    Protected,
    TrackingOn,
    TrackingAuthor,
    TrackedLastInsert,
    TrackedLastRemove,
    StaleText,
    AmbiguousLineRemoval,
    Damaged,
    Limit,
    ReaderEnded,
    HeadingMark,
    ListMark,
    NoteMark,
    Comment,
    Picture,
    Equation,
    LinkAddress,
    TableColumns,
    MergedCell,
    SectionBreak,
    LastCellParagraph,
    LastParagraph,
    NewTable,
    Computed,
    FormField,
    RangeMarker,
    AlternateContent,
    GeneratedText,
    UnsupportedStructure,
    ProofRead,
    ProofText,
    ProofStructure,
    ArrayFormula,
    DataTable,
    SharedFormulaAnchor,
    SheetTableHeader,
    SheetTableTotal,
    SheetTableTotalFormula,
    LockedCell,
    OutsideSheetPreview,
    SheetPreviewRows,
    SheetPreviewColumns,
    LiteralCellBreak,
    SheetRows,
    RichCell,
    AmbiguousNumber { first_bits: u64, second_bits: u64 },
    InvalidFormula(Box<FormulaRefusal>),
    FormulaShape,
    DateEntry,
    TimeEntry,
    DurationEntry,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormulaRefusal {
    formula: String,
    problem: String,
}

impl fmt::Debug for FormulaRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The rejected entry goes to the editing caller, not into debug logs.
        out.debug_struct("FormulaRefusal").finish_non_exhaustive()
    }
}

impl EditRefusal {
    pub(crate) fn invalid_formula(formula: &str, problem: impl Into<String>) -> Self {
        Self::InvalidFormula(Box::new(FormulaRefusal {
            formula: formula.into(),
            problem: problem.into(),
        }))
    }

    pub fn from_sheet_preview(text: &DocumentText) -> Option<Self> {
        crate::readers::sheets::edit_preview_refusal(text)
    }
}

impl fmt::Display for EditRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Self::AmbiguousNumber {
            first_bits,
            second_bits,
        } = self
        {
            return write!(
                out,
                "This could mean {} or {}. Enter the number without a thousands separator.",
                f64::from_bits(*first_bits),
                f64::from_bits(*second_bits)
            );
        }
        if let Self::InvalidFormula(detail) = self {
            return write!(out, "`{}` isn't a formula that Excel can store: {}. Write function names in English and put commas between arguments, e.g. `=SUM(A1,B1)`.", detail.formula, detail.problem);
        }
        if matches!(self, Self::SheetPreviewRows | Self::SheetPreviewColumns) {
            use crate::readers::sheets::{MAX_COLS, MAX_ROWS};
            let (limit, unit) = if *self == Self::SheetPreviewRows {
                (MAX_ROWS, "rows")
            } else {
                (MAX_COLS, "columns")
            };
            let limit = if limit >= 1_000 {
                format!("{},{:03}", limit / 1_000, limit % 1_000)
            } else {
                limit.to_string()
            };
            return write!(out, "AFT shows only the first {limit} {unit} of a sheet in this workbook, so it can't change it safely. Change it in Excel.");
        }
        out.write_str(match self {
            Self::ReadOnlyFormat => "AFT can read this file, but not change it yet.",
            Self::Signed => "AFT can't change a file with a digital signature.",
            Self::Encrypted => "AFT can't change a file that opens with a password.",
            Self::Protected => "This file is protected against changes.",
            Self::TrackingOn => "AFT can't change this file while Track Changes is on.",
            Self::TrackingAuthor => "A tracked Word change needs an author name and a valid date.",
            Self::TrackedLastInsert => "With Track Changes on, AFT can't add this at the very end without changing the last paragraph's formatting. Add it before the last paragraph.",
            Self::TrackedLastRemove => "With Track Changes on, AFT can't remove this at the very end and preserve the preceding paragraph's formatting.",
            Self::StaleText => "The file no longer shows the expected text. Read it again before editing.",
            Self::AmbiguousLineRemoval => "These lines look the same but have different formatting. Specify exactly which line to remove.",
            Self::Damaged => "AFT can't change a file that is damaged or incomplete.",
            Self::Limit => "This file or edit is too large for AFT to change safely.",
            Self::ReaderEnded => "AFT couldn't finish checking the change safely.",
            Self::HeadingMark => "AFT can't change the marks in front of an existing heading.",
            Self::ListMark => "AFT can't change the marks in front of an existing list item.",
            Self::NoteMark => "AFT can't change a note number or remove a paragraph that points to a note.",
            Self::Comment => "AFT can't change or remove someone else's comment.",
            Self::Picture => "AFT can't change a picture label or remove a paragraph that contains a picture.",
            Self::Equation => "AFT can't change the text inside an equation. Change it in Word.",
            Self::LinkAddress => "AFT can change the words of a link, but not its address.",
            Self::TableColumns => "AFT can't add or remove table columns.",
            Self::MergedCell => "AFT can only change the first cell in a group of merged cells.",
            Self::SectionBreak => "AFT can't remove a paragraph that ends a section.",
            Self::LastCellParagraph => "A table cell has to keep its last paragraph.",
            Self::LastParagraph => "A header or footer has to keep its last paragraph.",
            Self::NewTable => "AFT can add rows to a table, but not a new table yet.",
            Self::Computed => "Word fills in this text and would overwrite the change.",
            Self::FormField => "AFT can't change this text because it's a form field; change it in Word.",
            Self::RangeMarker => "AFT can't remove a paragraph that holds a bookmark, comment, or editing permission.",
            Self::AlternateContent => "This text has more than one version in Word, so AFT can't change it safely.",
            Self::GeneratedText => "AFT can't change text that only appears in its preview.",
            Self::UnsupportedStructure => "AFT can't make this change to the way the file is laid out yet.",
            Self::ProofRead | Self::ProofText | Self::ProofStructure => "AFT couldn't make the file read back as requested, so it wasn't changed.",
            Self::ArrayFormula => "AFT can't change a cell that belongs to an array formula.",
            Self::DataTable => "AFT can't change a cell that belongs to a what-if data table.",
            Self::SharedFormulaAnchor => "AFT can't change the first cell of a shared formula.",
            Self::SheetTableHeader => "AFT can't change the heading of an Excel table.",
            Self::SheetTableTotal => "AFT can't append rows where an Excel table has a totals row.",
            Self::SheetTableTotalFormula => "AFT can change a totals row label, but not a total stored in the table settings.",
            Self::LockedCell => "This cell is locked on a protected sheet.",
            Self::OutsideSheetPreview => "AFT can't change cells outside the rows and columns shown.",
            Self::LiteralCellBreak => "AFT can't change a cell that contains literal <br> text. Change it in Excel.",
            Self::SheetRows => "AFT can add rows only at the end and can't remove existing rows.",
            Self::RichCell => "AFT can't keep the different text styles in this cell for that change.",
            Self::FormulaShape => "This formula fills or reads several cells at once. AFT can't write that kind yet; SUMPRODUCT or one formula per cell works.",
            Self::DateEntry => "This cell holds a date. Write it like 2027-04-03, or like 2027-04-03 10:30 with a time.",
            Self::TimeEntry => "This cell holds a time. Write it like 10:30.",
            Self::DurationEntry => "This cell holds a duration. Write it like 36:15.",
            Self::AmbiguousNumber { .. } | Self::InvalidFormula(_) | Self::SheetPreviewRows | Self::SheetPreviewColumns => unreachable!(),
        })
    }
}

impl std::error::Error for EditRefusal {}

impl From<DocumentError> for EditRefusal {
    fn from(error: DocumentError) -> Self {
        match error {
            DocumentError::Protected => Self::Encrypted,
            DocumentError::Damaged { .. } => Self::Damaged,
            DocumentError::FileTooLarge { .. } | DocumentError::UnpacksTooLarge { .. } => {
                Self::Limit
            }
            DocumentError::ReaderEnded { .. } => Self::ReaderEnded,
            DocumentError::NotSupported => Self::ReadOnlyFormat,
        }
    }
}

/// Given a file's basename, return the names of its possible Office and LibreOffice locks.
/// The caller checks for them beside the original file.
pub fn lock_file_beside(name: impl AsRef<OsStr>) -> [OsString; 3] {
    fn affix(prefix: &str, name: &OsStr, suffix: &str) -> OsString {
        let mut result = OsString::from(prefix);
        result.push(name);
        result.push(suffix);
        result
    }
    let name = name.as_ref();
    // Word also replaces the first two characters of longer basenames with ~$.
    let shortened = name
        .to_str()
        .and_then(|name| {
            name.char_indices()
                .nth(2)
                .map(|(offset, _)| &name[offset..])
        })
        .map_or(name, OsStr::new);
    [
        affix("~$", name, ""),
        affix("~$", shortened, ""),
        affix(".~lock.", name, "#"),
    ]
}

pub(crate) fn check_request(
    format: Format,
    file_size: usize,
    request: EditRequest<'_>,
    limits: &Limits,
) -> Result<(), EditRefusal> {
    if !matches!(format, Format::Word | Format::Excel) {
        return Err(EditRefusal::ReadOnlyFormat);
    }
    if file_size as u64 > limits.file_bytes
        || request.old.len() > limits.text_bytes
        || request.new.len() > limits.text_bytes
    {
        return Err(EditRefusal::Limit);
    }
    Ok(())
}

pub(crate) fn check_text(text: &DocumentText) -> Result<(), EditRefusal> {
    for gap in &text.gaps {
        match gap.kind {
            GapKind::UnreadPart => return Err(EditRefusal::Damaged),
            GapKind::TextCut => return Err(EditRefusal::Limit),
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn readback(
    result: Result<DocumentText, DocumentError>,
) -> Result<DocumentText, EditRefusal> {
    let text = result.map_err(|_| EditRefusal::ProofRead)?;
    check_text(&text).map_err(|_| EditRefusal::ProofRead)?;
    Ok(text)
}

pub(crate) fn prove_exact(requested: &str, actual: &str) -> Result<(), EditRefusal> {
    if requested == actual {
        Ok(())
    } else {
        Err(EditRefusal::ProofText)
    }
}

pub(crate) fn run(
    format: Format,
    bytes: Vec<u8>,
    request: EditRequest<'_>,
    limits: &Limits,
) -> Result<EditedDocument, EditRefusal> {
    check_request(format, bytes.len(), request, limits)?;
    if bytes.starts_with(crate::format::COMPOUND_MAGIC) {
        return Err(
            if cfb::CompoundFile::open(std::io::Cursor::new(bytes))
                .is_ok_and(|file| file.is_stream("/EncryptedPackage"))
            {
                EditRefusal::Encrypted
            } else {
                EditRefusal::Damaged
            },
        );
    }
    if format == Format::Excel {
        crate::readers::sheets::edit::run(bytes, request, limits)
    } else {
        crate::readers::word::edit(bytes, request, limits)
    }
}
