//! Directory-read list surface adapter.

use aft_base::list_envelope::{ListEnvelope, Reason, Total, Unit};

pub fn scan_pages_envelope(shown: usize, total: usize, zoom: bool) -> ListEnvelope {
    let narrow: &'static [&'static str] = if zoom {
        &["symbols", "startLine", "endLine"]
    } else {
        &["startLine", "endLine"]
    };
    ListEnvelope::new(
        shown,
        Total::Exact(total),
        Unit::Items,
        vec![Reason::Cap],
        narrow,
    )
}

/// Distinguish incomplete enumeration from selecting a page of counted entries.
pub fn build_directory_envelope(
    shown: usize,
    total: usize,
    enumeration_cut: bool,
) -> Option<ListEnvelope> {
    let mut causes = Vec::new();
    if enumeration_cut {
        causes.push(Reason::Walk);
    }
    if shown < total {
        causes.push(Reason::Cap);
    }
    if causes.is_empty() {
        return None;
    }
    Some(ListEnvelope::new(
        shown,
        if enumeration_cut {
            Total::AtLeast(total)
        } else {
            Total::Exact(total)
        },
        Unit::Items,
        causes,
        &["path", "offset", "limit"],
    ))
}
