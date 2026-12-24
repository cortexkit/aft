use super::*;
use aft_base::memory::MemoryEstimate;

/// Retained identity-probe metadata, without reopening the repository.
pub fn root_commit_cache_memory() -> MemoryEstimate {
    root_commit_cache()
        .try_lock()
        .map_or_else(|_| MemoryEstimate::busy(), |cache| commit_cache(&cache))
}

fn commit_cache(cache: &RootCommitCache) -> MemoryEstimate {
    let mut bytes = cache.capacity() * size_of::<(PathBuf, CachedRootCommit)>();
    for (root, entry) in cache {
        bytes += root.capacity();
        let Some((stamp, commit)) = entry else {
            continue;
        };
        bytes += commit.capacity()
            + stamp.common_dir.capacity()
            + stamp.head.capacity()
            + [
                &stamp.git_marker_text,
                &stamp.commondir_text,
                &stamp.head_ref,
            ]
            .into_iter()
            .filter_map(Option::as_ref)
            .map(Vec::capacity)
            .sum::<usize>()
            + stamp.config_contents.capacity() * size_of::<Option<Vec<u8>>>()
            + stamp
                .config_contents
                .iter()
                .flatten()
                .map(Vec::capacity)
                .sum::<usize>()
            + stamp.replace_ref_contents.capacity() * size_of::<(PathBuf, Vec<u8>)>()
            + stamp
                .replace_ref_contents
                .iter()
                .map(|(path, text)| path.capacity() + text.capacity())
                .sum::<usize>()
            + stamp.watched.capacity() * size_of::<Option<RootCommitFileIdentity>>();
    }
    MemoryEstimate::partial(bytes as u64)
        .count("entries", cache.len())
        .count("capacity", cache.capacity())
        .gap("hash_table_control_bytes")
}

/// Retained in-process artifact-key memo, excluding the memo file on disk.
pub fn artifact_key_memo_memory() -> MemoryEstimate {
    let Some(state) = ARTIFACT_CACHE_KEY_MEMO_STATE.get() else {
        return memo(&ArtifactCacheKeyMemoState::default());
    };
    state
        .try_lock()
        .map_or_else(|_| MemoryEstimate::busy(), |state| memo(&state))
}

fn memo(state: &ArtifactCacheKeyMemoState) -> MemoryEstimate {
    let mut bytes = 0;
    let mut count = 0;
    for (root, entries) in &state.by_storage_root {
        bytes +=
            root.capacity() + size_of::<(PathBuf, BTreeMap<String, ArtifactCacheKeyMemoEntry>)>();
        count += entries.len();
        for (root_key, entry) in entries {
            bytes += size_of::<(String, ArtifactCacheKeyMemoEntry)>()
                + root_key.capacity()
                + entry.key.capacity()
                + entry.git_root_commit.capacity();
        }
    }
    MemoryEstimate::partial(bytes as u64)
        .count("storage_roots", state.by_storage_root.len())
        .count("entries", count)
        .gap("btree_nodes_and_spare_capacity")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_census_artifact_key_memo_tracks_roots_and_entries() {
        let mut state = ArtifactCacheKeyMemoState::default();
        let root = PathBuf::from("storage");
        state
            .by_storage_root
            .entry(root.clone())
            .or_default()
            .insert(
                "root-key".into(),
                ArtifactCacheKeyMemoEntry {
                    key: "cache-key".into(),
                    git_root_commit: "root-commit".into(),
                    recorded_at_ms: 0,
                },
            );
        let filled = memo(&state);
        assert_eq!(filled.counts["storage_roots"], 1);
        assert_eq!(filled.counts["entries"], 1);
        state.by_storage_root.remove(&root);
        let empty = memo(&state);
        assert_eq!(empty.counts["storage_roots"], 0);
        assert_eq!(empty.counts["entries"], 0);
        assert!(filled.estimated_bytes > empty.estimated_bytes);
    }

    #[test]
    fn owner_census_commit_cache_tracks_stamp_payload() {
        let mut cache = HashMap::new();
        let identity = RootCommitFileIdentity {
            #[cfg(unix)]
            inode: (0, 0),
            #[cfg(not(unix))]
            identity: crate::file_identity::symlink_metadata(Path::new("."))
                .unwrap()
                .1,
            contents: None,
        };
        let root = PathBuf::from("root");
        cache.insert(
            root.clone(),
            Some((
                RootCommitStamp {
                    common_dir: PathBuf::from(".git"),
                    common_dir_identity: identity,
                    git_marker: None,
                    git_marker_text: None,
                    commondir_text: None,
                    head: vec![0; 20],
                    head_ref: None,
                    config_contents: vec![Some(vec![0; 100])],
                    replace_ref_contents: Vec::new(),
                    watched: Vec::new(),
                },
                "identity".into(),
            )),
        );
        let filled = commit_cache(&cache);
        assert_eq!(filled.counts["entries"], 1);
        assert_eq!(filled.counts["capacity"], cache.capacity() as u64);
        cache.insert(root.clone(), None);
        let plain = commit_cache(&cache);
        assert_eq!(plain.counts["entries"], 1);
        assert!(filled.estimated_bytes.unwrap() - plain.estimated_bytes.unwrap() >= 120);
        cache.remove(&root);
        let empty = commit_cache(&cache);
        assert_eq!(empty.counts["entries"], 0);
        assert_eq!(empty.counts["capacity"], filled.counts["capacity"]);
        assert!(plain.estimated_bytes > empty.estimated_bytes);
    }
}
