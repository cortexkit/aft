use super::*;
use crate::test_allocations::live_bytes;
use std::mem::size_of;

fn freed(drop_group: impl FnOnce()) -> usize {
    let before = live_bytes();
    drop_group();
    before.checked_sub(live_bytes()).unwrap()
}

impl ApplicabilityCache {
    pub(in crate::lsp) fn measure_retained_heap(self, root: &Path) -> usize {
        let before = live_bytes();
        let mut entries = self.entries.into_inner();
        assert_eq!(entries.len(), 1);
        let (_, flight) = entries.drain().next().unwrap();
        let mut state = Arc::into_inner(flight).unwrap().state.into_inner();
        let (files, drop_candidates_and_markers) =
            state.result.take().unwrap().into_heap_probe_parts();
        assert_eq!(Arc::strong_count(&files), 1);
        assert_eq!(Arc::strong_count(&state.input_dirs), 1);

        let dependency_paths = state
            .dependencies
            .keys()
            .map(PathBuf::capacity)
            .sum::<usize>();
        let input_paths = state.inputs.iter().map(PathBuf::capacity).sum::<usize>();
        let directory_paths = state
            .input_dirs
            .iter()
            .map(PathBuf::capacity)
            .sum::<usize>();
        let file_paths = files.keys().map(PathBuf::capacity).sum::<usize>();
        let file_producers = files.values().flatten();
        let producer_paths = file_producers
            .clone()
            .map(|key| key.root.capacity())
            .sum::<usize>();
        let primary_path_bytes =
            dependency_paths + input_paths + directory_paths + file_paths + producer_paths;
        let (relative_path_bytes, repeated_path_bytes, path_table_bytes, compact_records) = {
            let paths = state
                .dependencies
                .keys()
                .chain(state.inputs.iter())
                .chain(state.input_dirs.iter())
                .chain(files.keys())
                .chain(file_producers.clone().map(|key| &key.root));
            let relative_len =
                |path: &PathBuf| path.strip_prefix(root).unwrap_or(path).as_os_str().len();
            let relative_path_bytes = paths.clone().map(relative_len).sum::<usize>();
            let absolute_path_bytes = paths
                .clone()
                .map(|path| path.as_os_str().len())
                .sum::<usize>();
            let unique_paths = paths.collect::<HashSet<_>>();
            let repeated_path_bytes = absolute_path_bytes
                - unique_paths
                    .iter()
                    .map(|path| path.as_os_str().len())
                    .sum::<usize>();
            // Use one packed path blob and one offset per unique path, plus an
            // offset at the end. Mark paths outside the root so lookups retain
            // their absolute meaning.
            let path_table_bytes = unique_paths
                .iter()
                .map(|path| relative_len(path))
                .sum::<usize>()
                + (unique_paths.len() + 1) * size_of::<u32>()
                + unique_paths
                    .iter()
                    .filter(|path| !path.starts_with(root))
                    .count()
                    * size_of::<u32>();
            let producer_count = file_producers.clone().count();
            let distinct_producers = file_producers.collect::<HashSet<_>>().len();
            // Preserve full validation metadata. Files index ranges in a flat
            // producer-ID list; each distinct (kind, root) is stored once.
            let compact_records = state.dependencies.len() * size_of::<(u32, PathState)>()
                + (state.inputs.len() + state.input_dirs.len() + producer_count) * size_of::<u32>()
                + state.input_identities.len() * size_of::<(u64, u64)>()
                + files.len() * size_of::<(u32, u32)>()
                + size_of::<u32>()
                + distinct_producers * size_of::<(super::super::registry::ServerKind, u32)>();
            (
                relative_path_bytes,
                repeated_path_bytes,
                path_table_bytes,
                compact_records,
            )
        };
        let file_producer_vectors = files
            .values()
            .map(|keys| keys.capacity() * size_of::<super::super::roots::ServerKey>())
            .sum::<usize>();

        let dependencies = freed(|| drop(state.dependencies));
        let inputs = freed(|| drop(state.inputs));
        let input_dirs = freed(|| drop(state.input_dirs));
        let identities = freed(|| drop(state.input_identities));
        let marker_names = freed(|| drop(state.marker_names));
        let file_index = freed(|| drop(files));
        let candidates_and_markers = freed(drop_candidates_and_markers);
        drop(state.config);
        drop(state.trigger_path);
        drop(entries);
        drop(self.metrics);
        let total = before.checked_sub(live_bytes()).unwrap();
        let untouched = total - dependencies - inputs - input_dirs - identities - file_index;
        let other = untouched - marker_names - candidates_and_markers;
        let relative_total = total - primary_path_bytes + relative_path_bytes;
        let compact_total = untouched + path_table_bytes + compact_records;
        println!(
            "applicability_heap_groups total={total} dependencies={dependencies} dependency_paths={dependency_paths} inputs={inputs} input_paths={input_paths} input_dirs={input_dirs} directory_paths={directory_paths} identities={identities} marker_names={marker_names} file_index={file_index} file_paths={file_paths} producer_paths={producer_paths} file_producer_vectors={file_producer_vectors} candidates_and_markers={candidates_and_markers} other={other}"
        );
        println!(
            "applicability_heap_model repeated_path_bytes={repeated_path_bytes} relative_total={relative_total} path_table_bytes={path_table_bytes} compact_records={compact_records} compact_total={compact_total}"
        );
        total
    }
}
