//! Challenge-driven Smart HTTP forwarding. The client never sees a credential.

use super::diagnostics::{Reason, Refusal as ProxyRefusal};
use super::git::{Operation, OperationKey};
use super::{Body, GitPeer, State};
use crate::local_secret::card_log::CardEnd;
use crate::local_secret::git_proxy::{basic, classify};
use crate::local_secret::refusal::{NothingGiven, Program, Refusal};
use http_body_util::BodyExt;
use hyper::body::{Body as _, Incoming};
use hyper::http::uri::PathAndQuery;
use hyper::{Request, Response, StatusCode, Version};
use secret_rules::target::ConnectAuthority;
use std::sync::{atomic::Ordering, Arc};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, ProxyRefusal>;

pub(super) struct ApprovalWait(Arc<crate::secret::requests::RequestActivity>);
impl ApprovalWait {
    pub(super) fn new(state: &State) -> Self {
        let counter = state.approvals.activity();
        counter.begin_wait();
        Self(counter)
    }
}
impl Drop for ApprovalWait {
    fn drop(&mut self) {
        self.0.finish_wait();
    }
}

pub(super) async fn forward(
    mut request: Request<Incoming>,
    authority: &ConnectAuthority,
    state: &Arc<State>,
    lease: Arc<tokio::sync::OwnedSemaphorePermit>,
) -> Result<Response<Body>> {
    let local = state.local.as_ref().expect("local forwarding mode");
    let endpoint = classify(request.method(), request.uri());
    let peer = request
        .extensions()
        .get::<GitPeer>()
        .filter(|peer| local.recheck(peer))
        .cloned();
    #[cfg(unix)]
    let mut restarted = state
        .git_after_restart(authority, peer.is_some() && endpoint.is_some())
        .await?;
    let websocket = request
        .headers()
        .get("upgrade")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let client_upgrade = websocket.then(|| hyper::upgrade::on(&mut request));
    let replayable = endpoint.as_ref().is_some_and(|endpoint| endpoint.discovery)
        && request.body().is_end_stream();
    let (mut parts, incoming) = request.into_parts();
    // Client-supplied authorization must not turn a public request into a probe,
    // nor escape onto an endpoint outside the approved Smart HTTP operation.
    parts.headers.remove("authorization");
    super::response::strip_hop_headers(&mut parts.headers, websocket);
    super::request_headers::drop_other_forms(&mut parts.headers);
    parts.headers.insert(
        "host",
        hyper::header::HeaderValue::from_str(&authority.authority())
            .map_err(|_| ProxyRefusal::new(Reason::InvalidRequest))?,
    );
    parts.headers.insert(
        "accept-encoding",
        hyper::header::HeaderValue::from_static("identity"),
    );
    parts.headers.remove("sec-websocket-extensions");
    let method = parts.method.clone();
    let uri = parts.uri.clone();
    let headers = parts.headers.clone();
    let mut outbound = Request::from_parts(
        parts,
        incoming
            .map_err(|_| super::response::io_error())
            .boxed_unsync(),
    );

    // Serialize one remote helper's discovery and credential installation across
    // connections. A second process (including pid reuse) has a different key.
    let mut operations = if endpoint.is_some() && peer.is_some() {
        Some(local.operations.lock().await)
    } else {
        None
    };
    let mut first = false;
    let index = if let (Some(operations), Some(peer), Some(endpoint)) =
        (&mut operations, &peer, &endpoint)
    {
        let key = OperationKey::new(peer, &authority.host, endpoint);
        let index = operations
            .iter()
            .position(|operation| operation.key == key)
            .unwrap_or_else(|| {
                first = true;
                operations.push(Operation {
                    key,
                    header: None,
                    #[cfg(unix)]
                    selector: None,
                });
                operations.len() - 1
            });
        Some(index)
    } else {
        None
    };
    let cached = index.and_then(|index| {
        operations.as_ref()?[index]
            .header
            .as_ref()
            .map(|header| Zeroizing::new(header.to_vec()))
    });
    let applied = cached.is_some() && local.sources.as_ref().is_some_and(|sources| sources.live());
    let upstream = super::request::connect_upstream(authority, state, websocket).await?;
    let reply = if applied {
        let sources = local.sources.as_ref().unwrap();
        let (authorization, stamp) = sources.authorization();
        let _authorization = authorization
            .hold(stamp)
            .ok_or_else(|| ProxyRefusal::new(Reason::GenerationInvalid))?;
        let _material = state.material_gate.lock();
        if !peer.as_ref().is_some_and(|peer| local.recheck(peer))
            || state.stopped.load(Ordering::Acquire)
        {
            return Err(ProxyRefusal::new(Reason::GenerationInvalid));
        }
        #[cfg(unix)]
        if let Some(selector) = operations.as_ref().unwrap()[index.unwrap()]
            .selector
            .clone()
        {
            state.note_dispatch(authority, selector)?;
        }
        dispatch(upstream, outbound, authority, cached.unwrap())?
    } else {
        if let (Some(index), Some(operations)) = (index, &mut operations) {
            operations[index].header.take();
        }
        route(&mut outbound, authority, upstream.http2())?;
        if state.holds_a_key() {
            super::request_headers::drop_parts(outbound.headers_mut());
        }
        upstream.send(outbound)
    };
    let mut response = reply
        .await
        .map_err(|_| ProxyRefusal::new(Reason::UpstreamSend))?;
    if applied {
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            operations.as_mut().unwrap().remove(index.unwrap());
        }
    } else if response.status() == StatusCode::UNAUTHORIZED && replayable {
        if let (Some(peer), Some(endpoint), Some(index)) = (&peer, &endpoint, index) {
            if first {
                let _waiting = ApprovalWait::new(state);
                #[cfg(unix)]
                let expected_source = restarted.source(endpoint)?;
                #[cfg(not(unix))]
                let expected_source = None;
                let approval = match &local.sources {
                    Some(sources) => {
                        sources
                            .approve(peer, &authority.host, endpoint, expected_source)
                            .await
                    }
                    None => Err(Refusal::SecretApprovalUnavailable),
                };
                match approval {
                    Ok(Some(approved))
                        if expected_source.is_none()
                            || expected_source == approved.git_source() =>
                    {
                        let log = approved.card_log();
                        #[cfg(unix)]
                        let source = approved.git_source();
                        let upstream = super::request::connect_upstream(authority, state, false)
                            .await
                            .inspect_err(|_| {
                                let reason = NothingGiven::ServerUnreachable;
                                local.refused(log.refuse(Refusal::nothing(Program::Git, reason)));
                            })?;
                        let mut retry = Request::new(super::full(bytes::Bytes::new()));
                        *retry.method_mut() = method;
                        *retry.uri_mut() = uri;
                        *retry.headers_mut() = headers;
                        let reply = approved
                            .deliver(|credential| {
                                let _material = state.material_gate.lock();
                                let stopped = state.stopped.load(Ordering::Acquire);
                                if stopped {
                                    log.ended(CardEnd::CommandEnded);
                                }
                                if stopped || !local.recheck(peer) {
                                    return Err(Refusal::SecretCallerUnverified {
                                        program: Program::Git,
                                    });
                                }
                                let header = basic(&credential);
                                state
                                    .install("git", credential.password.expose())
                                    .map_err(|_| Refusal::SecretNotMaskable)?;
                                state
                                    .install_basic_payload("git", &header[6..])
                                    .map_err(|_| Refusal::SecretNotMaskable)?;
                                #[cfg(unix)]
                                if let Some(source) = source {
                                    let selector = super::CredentialSelector::Git {
                                        path: endpoint.request_path().to_owned(),
                                        push: endpoint.operation()
                                            == crate::local_secret::GitOperation::Push,
                                        source,
                                    };
                                    state
                                        .note_dispatch(authority, selector.clone())
                                        .map_err(|_| Refusal::SecretNotMaskable)?;
                                    operations.as_mut().unwrap()[index].selector = Some(selector);
                                } else {
                                    state
                                        .disable_handover()
                                        .map_err(|_| Refusal::SecretNotMaskable)?;
                                }
                                let reply = dispatch(
                                    upstream,
                                    retry,
                                    authority,
                                    Zeroizing::new(header.to_vec()),
                                )
                                .map_err(|_| {
                                    Refusal::nothing(Program::Git, NothingGiven::HandoffFailed)
                                })?;
                                operations.as_mut().unwrap()[index].header = Some(header);
                                Ok(reply)
                            })
                            .await;
                        match reply {
                            Ok(Ok(reply)) => {
                                #[cfg(unix)]
                                restarted.released(endpoint);
                                log.delivered();
                                // Keep the original challenge until dispatch succeeds;
                                // denial or no answer must preserve its status/body.
                                response = reply
                                    .await
                                    .map_err(|_| ProxyRefusal::new(Reason::UpstreamSend))?;
                                if matches!(
                                    response.status(),
                                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                                ) {
                                    operations.as_mut().unwrap().remove(index);
                                }
                            }
                            Ok(Err(error)) | Err(error) => local.refused(log.refuse(error)),
                        }
                    }
                    Ok(Some(_)) => return Err(ProxyRefusal::new(Reason::ConnectCaller)),
                    Ok(None) => {}
                    Err(error) => local.refused(error),
                }
            }
        } else {
            local.git_caller_refused();
        }
    }
    drop(operations);
    #[cfg(unix)]
    drop(restarted);
    super::response::forward(response, state.clone(), client_upgrade, lease)
        .await
        .map_err(|_| ProxyRefusal::new(Reason::ResponseInvalid))
}

fn route(request: &mut Request<Body>, authority: &ConnectAuthority, http2: bool) -> Result<()> {
    let target = request
        .uri()
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"));
    if http2 {
        *request.uri_mut() = format!("https://{}{target}", authority.authority())
            .parse()
            .map_err(|_| ProxyRefusal::new(Reason::InvalidRequest))?;
        *request.version_mut() = Version::HTTP_2;
    } else {
        // A request that arrived over HTTP/2 still has its full URL here.
        *request.uri_mut() = target.into();
        *request.version_mut() = Version::HTTP_11;
    }
    Ok(())
}

fn dispatch(
    upstream: super::request::Upstream,
    mut request: Request<Body>,
    authority: &ConnectAuthority,
    header: Zeroizing<Vec<u8>>,
) -> Result<super::request::Reply> {
    route(&mut request, authority, upstream.http2())?;
    let mut value = hyper::header::HeaderValue::from_maybe_shared(super::secret_bytes(header))
        .map_err(|_| ProxyRefusal::new(Reason::InvalidRequest))?;
    value.set_sensitive(true);
    super::request_headers::drop_parts(request.headers_mut());
    super::request_headers::drop_other_paths(request.headers_mut());
    request.headers_mut().insert("authorization", value);
    Ok(upstream.send(request))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Git can speak HTTP/2 to the proxy while the server only speaks HTTP/1.1.
    /// An HTTP/2 request carries the full URL, but an HTTP/1.1 server gets only
    /// the path: servers may treat a full URL as an unknown path.
    #[test]
    fn local_proxy_sends_only_the_path_to_an_http1_server() {
        const TARGET: &str = "/org/repo.git/info/refs?service=git-upload-pack";
        let full = format!("https://localhost:8443{TARGET}");
        let authority = ConnectAuthority::parse("localhost:8443").unwrap();
        for received in [full.as_str(), TARGET] {
            for (http2, expected) in [(false, TARGET), (true, full.as_str())] {
                let mut request = Request::new(crate::secret_proxy::full(bytes::Bytes::new()));
                *request.uri_mut() = received.parse().unwrap();
                assert!(route(&mut request, &authority, http2).is_ok());
                assert_eq!(request.uri().to_string(), expected, "from {received}");
            }
        }
    }
}
