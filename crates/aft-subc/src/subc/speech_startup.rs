use std::{path::Path, sync::Arc};

use super::readiness;
use crate::{gh_shim_relay::GhRelay, gh_shim_speech::service};

pub(super) fn start(
    storage_dir: &Path,
    relay: &Arc<GhRelay>,
    control: &Arc<readiness::DaemonControl>,
    #[cfg(test)] before_open: Option<Box<dyn FnOnce() + Send>>,
) -> Arc<service::Service> {
    let speech_control = Arc::clone(control);
    #[cfg(test)]
    if let Some(before_open) = before_open {
        before_open();
    }
    service::start(
        storage_dir,
        relay,
        Arc::new(move |scope| {
            let control = Arc::clone(&speech_control);
            Box::pin(async move {
                control
                    .describe(&scope)
                    .await
                    .map_err(|error| error.to_string())
            })
        }),
        format!("{:p}", Arc::as_ptr(control)),
        control.advertises(subc_protocol::scope::SCOPE_DESCRIBE_OP),
    )
}
