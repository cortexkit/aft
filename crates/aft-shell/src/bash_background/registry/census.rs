use super::*;
use crate::bash_background::buffer::ArtifactSource;
use crate::memory::{sum_owner_memory, MemoryEstimate};
use std::sync::Weak;

static REGISTRIES: Mutex<Vec<Weak<RegistryInner>>> = Mutex::new(Vec::new());

pub(super) fn track(registry: &Arc<RegistryInner>) {
    let mut registries = REGISTRIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registries.retain(|entry| entry.strong_count() > 0);
    registries.push(Arc::downgrade(registry));
}

/// Include registries still held by shell workers after their roots are reaped.
pub fn registry_owner_memory() -> [MemoryEstimate; 3] {
    let registries = {
        let Ok(registries) = REGISTRIES.try_lock() else {
            return std::array::from_fn(|_| MemoryEstimate::busy());
        };
        registries
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>()
    };
    [
        sum_owner_memory(registries.iter().map(|r| {
            r.tasks
                .try_lock()
                .map_or_else(|_| MemoryEstimate::busy(), |r| r.owner_memory())
        })),
        sum_owner_memory(registries.iter().map(|r| artifact_owners(r))),
        sum_owner_memory(registries.iter().map(|r| read_records(r))),
    ]
}

pub(super) fn artifact_owners(registry: &RegistryInner) -> MemoryEstimate {
    let Ok(owners) = registry.persisted_artifact_owners.try_lock() else {
        return MemoryEstimate::busy();
    };
    let bytes = owners.capacity()
        * size_of::<(
            PathBuf,
            (String, super::super::persistence::DirectorySnapshot),
        )>()
        + owners
            .iter()
            .map(|(path, (owner, _))| path.capacity() + owner.capacity())
            .sum::<usize>();
    MemoryEstimate::partial(bytes as u64)
        .count("entries", owners.len())
        .count("capacity", owners.capacity())
        .gap("hash_table_control_bytes")
}

pub(super) fn read_records(registry: &RegistryInner) -> MemoryEstimate {
    let Ok(records) = registry.task_read_records.try_lock() else {
        return MemoryEstimate::busy();
    };
    let bytes = records.capacity() * size_of::<(PathBuf, Arc<task_access::TaskReadRecord>)>()
        + records
            .iter()
            .map(|(path, record)| path.capacity() + record.owner_bytes())
            .sum::<usize>();
    MemoryEstimate::partial(bytes as u64)
        .count("entries", records.len())
        .count("capacity", records.capacity())
        .gap("nested_task_metadata_and_detached_readers")
}

pub(super) fn metadata_heap_bytes(metadata: &PersistedTask) -> usize {
    metadata.task_id.capacity()
        + metadata.session_id.capacity()
        + metadata.command.capacity()
        + metadata.workdir.capacity()
        + metadata.project_root.as_ref().map_or(0, PathBuf::capacity)
        + metadata.pipeline_segments.capacity() * size_of::<String>()
        + metadata
            .pipeline_segments
            .iter()
            .map(String::capacity)
            .sum::<usize>()
        + [
            &metadata.shell_fingerprint,
            &metadata.shell_remote_job_id,
            &metadata.shell_remote_host,
            &metadata.harness,
            &metadata.launching_raw_harness,
            &metadata.pipeline_status_unavailable,
            &metadata.exit_marker_unavailable,
        ]
        .into_iter()
        .filter_map(Option::as_ref)
        .map(String::capacity)
        .sum::<usize>()
}

/// The streams of a task's output share one copy of the task's paths.
pub(super) fn buffer_heap_bytes(buffer: &BgBuffer) -> usize {
    let mut counted = None;
    let mut source = |source: &ArtifactSource| match source {
        ArtifactSource::Registered { paths, .. } => {
            if counted.replace(Arc::as_ptr(paths)) == Some(Arc::as_ptr(paths)) {
                0
            } else {
                aft_store::heap::COUNTS + size_of::<TaskPaths>() + path_heap_bytes(paths)
            }
        }
        #[cfg(test)]
        ArtifactSource::Exact(path) => path.capacity(),
    };
    match buffer {
        BgBuffer::Pipes { stdout, stderr } => source(stdout) + source(stderr),
        BgBuffer::Pty { combined } => source(combined),
    }
}

pub(super) fn path_heap_bytes(paths: &TaskPaths) -> usize {
    paths.task_id.capacity()
        + [
            &paths.session_dir,
            &paths.dir,
            &paths.control_dir,
            &paths.io_dir,
            &paths.json,
            &paths.stdout,
            &paths.stderr,
            &paths.exit,
            &paths.pipeline_status,
            &paths.pty,
            &paths.sandbox_unavailable,
            &paths.combined,
            &paths.command,
            &paths.wrapper,
            &paths.environment,
            &paths.manifest,
            &paths.sandbox_profile,
        ]
        .into_iter()
        .map(PathBuf::capacity)
        .sum::<usize>()
}
