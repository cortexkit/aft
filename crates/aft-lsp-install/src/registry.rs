use std::io;
use std::time::Duration;

use reqwest::header::{ACCEPT, LOCATION, USER_AGENT};
use reqwest::{Client, Url};
use serde_json::Value;

use crate::cache_paths::encode_cache_key;
use crate::http::{self, bounded, http_error};

pub const DEFAULT_REGISTRY: &str = "https://registry.npmjs.org";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 5;

#[derive(Clone)]
pub struct Registry {
    client: Client,
    base: Url,
}

impl Registry {
    /// Use a client from `http::client_builder`, with automatic redirects off.
    pub fn new(client: Client, mut base: Url) -> io::Result<Self> {
        check_url(&base, base.host_str())?;
        if !base.path().ends_with('/') {
            base.path_segments_mut()
                .map_err(|()| invalid("invalid npm registry base URL"))?
                .push("");
        }
        Ok(Self { client, base })
    }

    pub async fn probe(
        &self,
        package: &str,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> io::Result<Value> {
        let package = encode_cache_key(package);
        let package = match package.strip_prefix("%40") {
            Some(scoped) => format!("@{scoped}"),
            None => package,
        };
        let url = self.base.join(&package).map_err(invalid)?;
        bounded(PROBE_TIMEOUT, cancelled, self.fetch(url)).await
    }

    async fn fetch(&self, mut url: Url) -> io::Result<Value> {
        for hop in 0..=MAX_REDIRECTS {
            check_url(&url, self.base.host_str())?;
            let response = self
                .client
                .get(url.clone())
                .header(ACCEPT, "application/json")
                .header(USER_AGENT, http::USER_AGENT)
                .send()
                .await
                .map_err(http_error)?;
            if !response.status().is_redirection() {
                let document: Value = response
                    .error_for_status()
                    .map_err(http_error)?
                    .json()
                    .await
                    .map_err(http_error)?;
                if !document.is_object() {
                    return Err(invalid("npm registry response is not a package document"));
                }
                return Ok(document);
            }
            if hop == MAX_REDIRECTS {
                return Err(invalid("too many npm registry redirects (limit 5)"));
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|location| location.to_str().ok())
                .ok_or_else(|| invalid("npm registry redirect lacks a valid Location"))?;
            url = url.join(location).map_err(invalid)?;
        }
        unreachable!("redirect loop returns at the last hop")
    }
}

fn check_url(url: &Url, registry_host: Option<&str>) -> io::Result<()> {
    if url.scheme() != "https"
        || registry_host.is_none()
        || url.host_str() != registry_host
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid(
            "npm registry URL must use HTTPS on the registry host",
        ));
    }
    Ok(())
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
