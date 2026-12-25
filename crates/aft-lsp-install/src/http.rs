use std::future::Future;
use std::io;
use std::time::Duration;

use reqwest::{redirect::Policy, Client, ClientBuilder};
use tokio::time;

pub const USER_AGENT: &str = "aft-lsp-install";

/// Use this builder for test clients too, overriding only the trust roots and DNS.
pub fn client_builder() -> ClientBuilder {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .https_only(true)
        .proxy(aft_base::outbound_proxy::for_reqwest())
}

pub fn platform_client() -> io::Result<Client> {
    client_builder()
        .use_preconfigured_tls(aft_base::platform_tls::client_config().map_err(io::Error::other)?)
        .build()
        .map_err(http_error)
}

pub(crate) fn http_error(error: reqwest::Error) -> io::Error {
    let kind = if error.is_timeout() {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::Other
    };
    // Redirect targets may have signed query strings. Keep them out of logs.
    io::Error::new(kind, error.without_url())
}

pub(crate) fn check_cancel(cancelled: impl FnOnce() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "install cancelled",
        ))
    } else {
        Ok(())
    }
}

/// The caller supplies one future for the entire logical operation, including its body.
pub(crate) async fn bounded<T>(
    limit: Duration,
    cancelled: impl Fn() -> bool,
    operation: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    check_cancel(&cancelled)?;
    tokio::select! {
        biased;
        error = async {
            let mut poll = time::interval(Duration::from_millis(50));
            loop {
                poll.tick().await;
                if let Err(error) = check_cancel(&cancelled) {
                    break error;
                }
            }
        } => Err(error),
        result = time::timeout(limit, operation) => result.map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, format!("HTTP operation exceeded {} s", limit.as_secs()))
        })?,
    }
}
