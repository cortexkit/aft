use aft_base::list_envelope::{ListEnvelope, Reason, Total, Unit};

pub fn build_conflict_lines_envelope(shown: usize, total: usize) -> Option<ListEnvelope> {
    (shown < total).then(|| {
        ListEnvelope::new(
            shown,
            Total::Exact(total),
            Unit::Lines,
            vec![Reason::Budget],
            &["path"],
        )
    })
}
