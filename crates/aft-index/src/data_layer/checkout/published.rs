//! Opening one published generation of a checkout.

use super::*;
use crate::data_layer::content::StateGraph;

impl Published {
    pub(super) fn open(
        root: PathBuf,
        identity: String,
        graph_of: StateGraph,
        state: CheckoutState,
        segments: Vec<Arc<Segment>>,
        snapshot: Snapshot,
        memory_epoch: Arc<std::sync::atomic::AtomicU64>,
    ) -> Result<Self, DataError> {
        // Vectors come and go with every fill of the repository. Held open
        // here, a merged-away vector segment would keep its disk space.
        let segments = segments
            .into_iter()
            .filter(|segment| !super::super::vectors::vector_only(segment))
            .collect::<Vec<_>>();
        let mut sections = Vec::new();
        let mut texts = Vec::new();
        for (index, segment) in segments.iter().enumerate() {
            if let Some(text) = TextSegment::open(segment).map_err(DataError::store)? {
                sections.push((index, text.sections()));
                texts.push(text);
            }
        }
        let text = TextLocator::build(&texts).map_err(DataError::store)?;
        let membership = TextMembership::build(&state, &text);
        drop(texts);
        // Another checkout can supply current records while this publication
        // names old fragments. Only pair them if the producer was validated.
        let only_graph_differs = graph_of.only_graph_differs();
        let graph_version = match graph_of {
            StateGraph::Current(version) => Some(version),
            StateGraph::Other { .. } | StateGraph::None => None,
        };
        let graph_built = graph_version.is_some();
        let mut files = Vec::new();
        let mut unparsed = BTreeSet::new();
        let mut documents = Vec::new();
        for (index, record) in state.paths().iter().enumerate() {
            if record.kind != PathKind::Symlink
                && super::super::text_scope::is_document_path(&record.path)
            {
                documents.push(index);
            }
            if !graph_built && !only_graph_differs {
                continue;
            }
            let Some(fragment) = state.fragment(index) else {
                if is_unparsed(record)
                    && !state.skipped_parses().contains_key(record.path.as_slice())
                {
                    unparsed.insert(record.path.to_vec());
                }
                continue;
            };
            if !graph_built {
                continue;
            }
            // A path that is not UTF-8 is never parsed.
            files.extend(StoredFile::new(
                record.path.clone(),
                crate::data_layer::content::record_key(record.content, &record.language),
                FragmentKey::from_digest(fragment),
            ));
        }
        // A state from another extractor, or without a stamp, serves text
        // alone. Missing records or fragments also make the graph unbuilt;
        // the checkout's own bind builds it again (see `needs_build`), while a read-only bind
        // answers text alone instead of failing.
        let (graph, graph_built) = match StoredSlices::open_files_if_held(segments.clone(), files)
            .map_err(DataError::Store)?
        {
            Held::All(graph) => (graph, graph_built),
            Held::Missing(what) => {
                crate::slog_info!(
                    "index store call graph of {} needs a rebuild: {what}",
                    root.display()
                );
                let graph = match StoredSlices::open_files_if_held(segments.clone(), Vec::new())
                    .map_err(DataError::Store)?
                {
                    Held::All(graph) => graph,
                    Held::Missing(what) => return Err(DataError::Store(what)),
                };
                unparsed.clear();
                (graph, false)
            }
        };
        let path_texts = PathTextMemo::new(state.paths().len());
        graph.track_memory(Arc::clone(&memory_epoch));
        Ok(Self {
            owner: Self::track_owner(&root, &identity, &segments, &sections),
            root,
            identity,
            state,
            segments,
            texts: sections,
            membership,
            documents,
            graph: Arc::new(graph),
            graph_version,
            graph_built,
            only_graph_differs,
            unparsed,
            dead_code: Arc::new(DeadCodeMemo::new(memory_epoch)),
            path_texts,
            lease: RwLock::new(Arc::new(snapshot)),
        })
    }

    /// The text segments, in the order the membership indexes them.
    pub(super) fn texts(&self) -> Result<Vec<TextSegment<'_>>, DataError> {
        Ok(self
            .texts
            .iter()
            .map(|(index, sections)| TextSegment::with_sections(&self.segments[*index], *sections))
            .collect())
    }
}
