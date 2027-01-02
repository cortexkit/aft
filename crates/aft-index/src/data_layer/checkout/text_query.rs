//! Finding a view's text candidates.

use aft_store::text::{candidates as scoped_candidates, candidates_among, Query, Scope};

use super::{CheckoutView, DataError};

impl CheckoutView {
    /// Paths left out of the text index for size; known binaries are not text.
    #[doc(hidden)]
    pub fn size_skipped_paths(
        &self,
        max_size: u64,
    ) -> Result<Vec<(&[u8], std::time::SystemTime)>, DataError> {
        use aft_store::checkout::PathKind;

        let texts = self.published.texts()?;
        let state = self.state();
        let current = self.current_state();
        Ok(self
            .members(&texts)
            .unchecked_positions()
            .map(|index| &state.paths()[index])
            .chain(self.text.paths().filter_map(|path| current.get(path)))
            .filter(|record| {
                record.stat.size > max_size
                    && !matches!(record.kind, PathKind::Binary | PathKind::Symlink)
            })
            .map(|record| {
                (
                    record.path.as_slice(),
                    super::super::text_scope::modified_at(record.stat.mtime_ns),
                )
            })
            .collect())
    }
}

/// [`CheckoutView::text_candidates`]. A whole-checkout search reads the
/// view's grouped members, built once on the view's first lookup, rather
/// than walking, grouping and sorting every published path for each pattern.
/// A directory search still walks only that directory's paths.
pub(super) fn candidates(
    view: &CheckoutView,
    query: &Query,
    scope: Scope<'_>,
) -> Result<Vec<Vec<u8>>, DataError> {
    let published = &view.published;
    let texts = published.texts()?;
    match scope {
        Scope::All => candidates_among(
            &published.state,
            view.members(&texts),
            &texts,
            &view.text,
            query,
        ),
        Scope::Directory(_) => scoped_candidates(
            &published.state,
            &published.membership,
            &texts,
            &view.text,
            query,
            scope,
        ),
    }
    .map_err(DataError::store)
}
