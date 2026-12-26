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
    let Some(connection_file) = configured_connection_file() else {
        return;
    };
    // A service that has ended leaves its file behind. Some systems take
    // seconds to refuse a connection to it, so look at its process first.
    let running = subc_transport::connection_file::read_for_client(&connection_file)
        .is_ok_and(|service| aft_base::process_identity::is_process_alive(service.pid));
    if !running {
        return;
    }
    if let Some(modules) = every_module(&connection_file) {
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

#[cfg(test)]
mod tests;
