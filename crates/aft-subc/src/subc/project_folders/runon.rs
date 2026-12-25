//! On-demand verification for a runon workdir missing from the published folders.
use super::{
    verify_paths, DirIdentity, EntorhinalRegistry, EnumerateReply, ModuleTransport, ResolveReply,
    Version,
};
use crate::bash_background::WorkdirFolderRefresh;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const REFRESH_BUDGET: Duration = Duration::from_secs(2);
const ENUMERATION_WINDOW: Duration = Duration::from_secs(3);

type Folders = Vec<(PathBuf, DirIdentity)>;
type ProjectCache = Arc<Mutex<Option<Attempt>>>;
type ActiveProjects = HashMap<(PathBuf, String), (ProjectCache, Instant)>;

struct Attempt {
    version: Version,
    started: Instant,
    folders: Folders,
}

fn project_cache(connection: &Path, project: &str) -> ProjectCache {
    static PROJECTS: LazyLock<parking_lot::Mutex<ActiveProjects>> = LazyLock::new(Default::default);
    let mut projects = PROJECTS.lock();
    let now = Instant::now();
    projects.retain(|_, (cache, used)| {
        now.duration_since(*used) < ENUMERATION_WINDOW || Arc::strong_count(cache) > 1
    });
    let (cache, used) = projects
        .entry((connection.to_owned(), project.to_owned()))
        .or_insert_with(|| (Arc::default(), now));
    *used = now;
    cache.clone()
}

pub(in crate::subc) fn for_project(
    connection: PathBuf,
    origin: PathBuf,
    project: String,
) -> WorkdirFolderRefresh {
    let transport = ModuleTransport::entorhinal(
        connection.clone(),
        subc_protocol::BindIdentity::new("aft", "aft-project-folder-lookup"),
    );
    let resolver = transport.clone();
    with_registry(
        connection,
        project,
        move || {
            let origin = origin.clone();
            let resolver = EntorhinalRegistry(resolver.clone());
            async move { resolver.resolve_async(&origin).await }
        },
        move || EntorhinalRegistry(transport.clone()).enumerate_async(),
    )
}

pub(in crate::subc) fn with_registry<R, E>(
    connection: PathBuf,
    project: String,
    resolve: impl Fn() -> R + Send + Sync + 'static,
    enumerate: impl Fn() -> E + Send + Sync + 'static,
) -> WorkdirFolderRefresh
where
    R: Future<Output = Result<ResolveReply, String>> + Send + 'static,
    E: Future<Output = Result<EnumerateReply, String>> + Send + 'static,
{
    WorkdirFolderRefresh(Arc::new(move || {
        let project = project.clone();
        let cache = project_cache(&connection, &project);
        let resolve = resolve();
        let enumerate = enumerate();
        bounded(async move { refresh(&cache, &project, resolve, enumerate).await })
    }))
}

fn bounded(work: impl Future<Output = Folders> + Send + 'static) -> Folders {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // Shell admission is synchronous. Keep the module call and filesystem
    // verification off the frame loop and bound even the wait for runtime setup.
    let started = Instant::now();
    if std::thread::Builder::new()
        .name("aft-runon-project-folders".into())
        .spawn(move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let result = runtime.block_on(async {
                    tokio::time::timeout(REFRESH_BUDGET.saturating_sub(started.elapsed()), work)
                        .await
                        .unwrap_or_default()
                });
                let _ = tx.send(result);
                // A slow filesystem check must not hold up the caller on timeout.
                runtime.shutdown_background();
            }
        })
        .is_err()
    {
        return Vec::new();
    }
    rx.recv_timeout(REFRESH_BUDGET.saturating_sub(started.elapsed()))
        .unwrap_or_default()
}

async fn refresh(
    cache: &ProjectCache,
    project: &str,
    resolve: impl Future<Output = Result<ResolveReply, String>>,
    enumerate: impl Future<Output = Result<EnumerateReply, String>>,
) -> Folders {
    let mut cache = cache.lock().await;
    // Read the current version even after a refusal: an approval advances the
    // generation and must take effect before the enumeration window expires.
    let Ok(reply) = resolve.await else {
        return Vec::new();
    };
    if reply.gone || reply.project_id != project {
        return Vec::new();
    }
    let observed = Version {
        incarnation: reply.incarnation,
        generation: reply.generation,
    };
    if let Some(attempt) = cache.as_ref() {
        if attempt.version == observed && attempt.started.elapsed() < ENUMERATION_WINDOW {
            return attempt.folders.clone();
        }
    }
    // Record the attempt before waiting, so a failed or timed-out enumeration
    // also suppresses repeated reads of the same version.
    let attempt = cache.insert(Attempt {
        version: observed.clone(),
        started: Instant::now(),
        folders: Vec::new(),
    });
    let Ok(reply) = enumerate.await else {
        return Vec::new();
    };
    let version = Version {
        incarnation: reply.incarnation.clone(),
        generation: reply.generation,
    };
    if !version.covers(&observed) {
        return Vec::new();
    }
    let project = project.to_owned();
    let Ok(folders) = tokio::task::spawn_blocking(move || {
        verify_paths(&reply, &project)
            .0
            .into_iter()
            .map(|(root, identity)| (root.into_path_buf(), identity))
            .collect::<Folders>()
    })
    .await
    else {
        return Vec::new();
    };
    attempt.version = version;
    attempt.folders = folders;
    attempt.folders.clone()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{catalog, record, resolution};
    use super::*;
    use aft_base::test_links::RealPath as _;
    use std::future::{pending, ready};

    #[tokio::test]
    async fn concurrent_runon_misses_share_verified_generation_only() {
        let project = "project-one";
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().real_path().unwrap();
        let approved = catalog(&[&root], &[record(&root, "approved")], 1);
        let resolve = || ready(Ok(resolution(&root, 1, "fixture")));
        let cache = Arc::default();
        let (first, second) = tokio::join!(
            refresh(&cache, project, resolve(), async {
                tokio::task::yield_now().await;
                Ok(approved.clone())
            }),
            refresh(&cache, project, resolve(), async {
                panic!("a concurrent miss at the same version must share the enumeration")
            })
        );
        assert_eq!(
            first,
            [(root.clone(), super::super::dir_identity(&root).unwrap())]
        );
        assert_eq!(second, first);
        assert!(
            refresh(&cache, project, ready(Err("offline".into())), async {
                panic!("must resolve before enumerating")
            })
            .await
            .is_empty()
        );
        assert!(
            refresh(
                &cache,
                project,
                ready(Ok(resolution(&root, 2, "fixture"))),
                ready(Ok(approved))
            )
            .await
            .is_empty(),
            "an enumeration older than resolve must not verify approvals"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_runon_enumeration_is_not_retried_at_the_same_version() {
        let project = "project-one";
        let root = Path::new("/fixture");
        let resolve = || ready(Ok(resolution(root, 1, "fixture")));
        let cache = Arc::default();
        assert!(tokio::time::timeout(
            REFRESH_BUDGET,
            refresh(&cache, project, resolve(), pending())
        )
        .await
        .is_err());
        assert!(refresh(&cache, project, resolve(), async {
            panic!("a timed-out enumeration counts toward the enumeration window")
        })
        .await
        .is_empty());
    }
}
