//! Which modules besides Prefrontal offer `gh.route`, noted for `gh --status`.
//!
//! The note decides nothing, and only the whole module list can tell. A person
//! asks for the status rarely, so the list is read here and not for every `gh`
//! command.

use super::*;

/// The status waits at most this long for a service that runs but doesn't
/// answer.
const BUDGET: Duration = Duration::from_millis(500);

/// Add what the running service lists to the note. Without a service, or
/// without an answer in time, the note stays as it is.
pub(super) fn update(paths: &StatePaths) {
    if enable_gate::operator_disabled() {
        return;
    }
    if let Some(connection_file) = configured_connection_file() {
        update_from(paths, &connection_file);
    }
}

fn update_from(paths: &StatePaths, connection_file: &Path) {
    // A service that has ended leaves its file behind. Some systems take
    // seconds to refuse a connection to it, so look at its process first.
    let running = subc_transport::connection_file::read_for_client(connection_file)
        .is_ok_and(|service| aft_base::process_identity::is_process_alive(service.pid));
    if !running {
        return;
    }
    if let Some(modules) = every_module(connection_file) {
        record_unexpected_gh_route_advertisers(
            paths,
            &route_holder(&modules).unexpected_advertisers,
        );
    }
}

fn every_module(connection_file: &Path) -> Option<Vec<subc_client_rs::CatalogEntry>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .ok()?;
    let listed = runtime.block_on(async {
        tokio::time::timeout(BUDGET, async {
            let options = ConsumerOptions {
                call_timeout: BUDGET,
                handshake_timeout: BUDGET,
                ..ConsumerOptions::default()
            };
            let consumer = SubcConsumer::connect(connection_file, options).await.ok()?;
            let reply = consumer.catalog_snapshot(None).await.ok()?;
            Some(reply.modules)
        })
        .await
        .ok()
        .flatten()
    });
    // A name lookup or connect that hangs must not hold up the status either.
    runtime.shutdown_background();
    listed
}

pub(super) fn unexpected_gh_route_advertisers(paths: &StatePaths) -> Option<Vec<String>> {
    serde_json::from_slice(&read_plain(&paths.unexpected_gh_route_advertisers).ok()?)
        .ok()
        .filter(|advertisers: &Vec<String>| !advertisers.is_empty())
}

pub(super) fn record_unexpected_gh_route_advertisers(paths: &StatePaths, advertisers: &[String]) {
    if advertisers.is_empty() {
        return;
    }
    let mut recorded = unexpected_gh_route_advertisers(paths)
        .unwrap_or_default()
        .into_iter()
        .collect::<BTreeSet<_>>();
    recorded.extend(advertisers.iter().cloned());
    let Ok(bytes) = serde_json::to_vec(&recorded.into_iter().collect::<Vec<_>>()) else {
        return;
    };
    let _ = crate::private_storage::open_root(&paths.root);
    let temporary = paths.unexpected_gh_route_advertisers.with_extension("tmp");
    if write_plain(&temporary, &bytes).is_ok() {
        let _ = fs::rename(temporary, &paths.unexpected_gh_route_advertisers);
    }
}

#[cfg(test)]
mod tests;
