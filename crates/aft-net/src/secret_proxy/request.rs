use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, BodyStream, StreamBody};
use hyper::body::{Body as _, Frame, Incoming};
use hyper::{Request, Response, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use secret_rules::location::{
    bearer_scheme, can_be_filled, evaluate_request_with_connect, is_json_string_value,
    json_string_texts, validate_json_request, HeaderField, LabelOutcome, Location, RequestRefusal,
    RequestView,
};
use secret_rules::material::{check_admissible, encode_for_location, MaterialRefusal};
use secret_rules::target::{authority_matches_connect, normalize_request_target, ConnectAuthority};
use zeroize::Zeroizing;

use super::diagnostics::{
    log_approval_refusal, refusal_line, scrubbed_refusal_body, Reason, Refusal,
};
use super::unfilled::{named_in_head, Cause, Unsettled};
use super::{full, refusal, Body, State};

pub(super) async fn forward(
    request: Request<Incoming>,
    authority: ConnectAuthority,
    state: Arc<State>,
    refused_upload: Arc<AtomicBool>,
) -> Result<Response<Body>, std::convert::Infallible> {
    let mut audit = super::audit::RequestAudit::new(&state, &authority, &request);
    let lease = state
        .requests
        .clone()
        .try_acquire_owned()
        .ok()
        .map(Arc::new);
    let websocket = request
        .headers()
        .get("upgrade")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let http1 = matches!(request.version(), Version::HTTP_10 | Version::HTTP_11);
    let mut unread_body = !request.body().is_end_stream();
    let fallback = state
        .config
        .scanned_labels
        .first()
        .map(String::as_str)
        .unwrap_or("");
    let result = if let Some(lease) = &lease {
        prepare_and_send(
            request,
            &authority,
            &state,
            lease.clone(),
            &mut audit,
            &mut unread_body,
        )
        .await
    } else {
        Err(Refusal::new(Reason::RequestLimit))
    };
    let diagnostic = match &result {
        Ok(response) => response.extensions().get::<Refusal>(),
        Err(error) => Some(error),
    };
    if let Some(error) = diagnostic {
        let label = if error.label.is_empty() {
            fallback
        } else {
            &error.label
        };
        if !error.unfilled.is_empty() {
            for (label, cause) in &error.unfilled {
                state.key_unfilled(label, &authority.host, *cause, false);
            }
        } else if let Some(outcome) = error.outcome {
            log_approval_refusal(
                &state,
                error.reason,
                label,
                &authority.host,
                error.approval.as_ref(),
                Some(outcome),
                None,
            );
            state.approval_refused(label, &authority.host, error.reason);
        } else {
            log_approval_refusal(
                &state,
                error.reason,
                label,
                &authority.host,
                None,
                None,
                error.vault_code.as_deref(),
            );
        }
        if result.is_err() {
            audit.refused_for(&error.label);
        }
    }
    let close_upload = http1 && unread_body && diagnostic.is_some();
    let mut response = result.unwrap_or_else(|error| {
        let label = if error.label.is_empty() {
            fallback
        } else {
            &error.label
        };
        // A label or host can spell an installed key; omit them if scrubbing fails.
        let bytes = scrubbed_refusal_body(&state, error.reason, label, &authority.host)
            .unwrap_or_else(|_| Bytes::from(refusal_line(error.reason, "", "")));
        let mut response = refusal(bytes);
        if websocket {
            response.headers_mut().insert(
                "connection",
                hyper::header::HeaderValue::from_static("close"),
            );
        }
        response
    });
    if close_upload {
        refused_upload.store(true, Ordering::Release);
        response.headers_mut().insert(
            "connection",
            hyper::header::HeaderValue::from_static("close"),
        );
    }
    let (parts, body) = response.into_parts();
    Ok(Response::from_parts(
        parts,
        body.map_frame(move |frame| {
            let _ = &lease;
            frame
        })
        .boxed_unsync(),
    ))
}

async fn prepare_and_send(
    mut request: Request<Incoming>,
    authority: &ConnectAuthority,
    state: &Arc<State>,
    lease: Arc<tokio::sync::OwnedSemaphorePermit>,
    audit: &mut super::audit::RequestAudit<'_>,
    unread_body: &mut bool,
) -> Result<Response<Body>, Refusal> {
    let fail = || Refusal::new(Reason::InvalidRequest);
    if state.stopped.load(Ordering::Acquire) {
        return Err(Refusal::new(Reason::Stopped));
    }
    if !state.generation_valid() {
        return Err(Refusal::new(Reason::GenerationInvalid));
    }
    let target = request
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or("/")
        .to_owned();
    // HTTP/2 carries :authority in the URI, not in HeaderMap. Inspect both it
    // and every Host value before reducing the URI to an origin-form target.
    if request.headers().get_all("host").iter().any(|h| {
        h.to_str()
            .ok()
            .is_none_or(|h| authority_matches_connect(authority, Some(h), None, &target).is_err())
    }) || authority_matches_connect(
        authority,
        None,
        request.uri().authority().map(|a| a.as_str()),
        &target,
    )
    .is_err()
    {
        return Err(Refusal::new(Reason::HostMismatch));
    }
    if request.uri().scheme_str().is_some_and(|s| s != "https")
        || (request.version() != Version::HTTP_2 && request.uri().authority().is_some())
    {
        return Err(fail());
    }
    if state.local.is_some() {
        return super::git_request::forward(request, authority, state, lease).await;
    }
    let ws = request
        .headers()
        .get("upgrade")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let client_upgrade = ws.then(|| hyper::upgrade::on(&mut request));
    let (mut parts, mut incoming) = request.into_parts();
    // Runtime-built labels cannot widen the labels scanned at launch.
    {
        for value in parts.headers.values() {
            for (offset, byte) in value.as_bytes().iter().enumerate() {
                if *byte != b'{' {
                    continue;
                }
                if let Some(placeholder) =
                    secret_rules::placeholder::parse_at(value.as_bytes(), offset)
                {
                    if !state
                        .config
                        .scanned_labels
                        .iter()
                        .any(|label| label == placeholder.label)
                    {
                        return Err(Refusal::for_label(
                            Reason::UnscannedLabel,
                            placeholder.label,
                        ));
                    }
                }
            }
        }
    }
    // Only inspect JSON we can read as sent. Other content codings stay on the
    // streaming path, including when a header or query carries a placeholder.
    let opaque_body = parts.headers.get_all("content-encoding").iter().any(|v| {
        v.to_str().map_or(true, |encoding| {
            !encoding.trim().eq_ignore_ascii_case("identity")
        })
    });
    let inspect_json = !opaque_body
        && parts
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(secret_rules::location::is_json_content_type);
    let (body, overflow) = if inspect_json {
        buffer_json(&mut incoming).await?
    } else {
        (body_buffer(false), None)
    };
    *unread_body = !incoming.is_end_stream();
    let opaque_body = opaque_body || overflow.is_some();
    let has_json = inspect_json && !opaque_body;
    let location_body = (!opaque_body).then_some(body.as_slice());
    let path = target.split(['?', '#']).next().unwrap_or("/");
    let path = normalize_request_target(path).map_err(|_| fail())?;
    let addressed = crate::secret::ApiKeyTarget {
        scheme: "https".into(),
        host: crate::secret::port_targets::vault_host(&authority.host),
        port: Some(state.vault_port(authority.port)),
        path: String::from_utf8(path.wire).map_err(|_| fail())?,
    };
    // In an oversized JSON body, discover labels only within the first 1 MiB.
    // A discovered label that needs a JSON location is refused before sending.
    // Otherwise replay this prefix and stream the tail without inspecting it.
    let mut labels: Vec<_> = state
        .config
        .scanned_labels
        .iter()
        .filter(|label| {
            named_in_head(&target, &parts.headers, label)
                || (inspect_json && super::audit::mentions(&body, label))
        })
        .cloned()
        .collect();
    let headers = parts
        .headers
        .iter()
        .map(|(n, v)| HeaderField::value(n.as_str(), v.as_bytes()))
        .collect();
    let structure = RequestView::new(&target, headers).with_body(location_body.unwrap_or_default());
    // Half of a surrogate pair, which some programs send, only rules out a key
    // in the body. Without one, the body goes out as it came.
    let mut keyless_body = false;
    if has_json && !labels.is_empty() {
        match validate_json_request(&structure) {
            Ok(()) => {}
            Err(RequestRefusal::LoneSurrogate) => keyless_body = true,
            Err(_) => return Err(Refusal::new(Reason::BodyInvalid)),
        }
    }
    if evaluate_request_with_connect(&structure, authority, &[], &[])
        .refusal
        .is_some()
    {
        return Err(fail());
    }
    // Don't ask the vault, and with it a person, about a key that has no place
    // in this request. A key's real location is known only once it is released.
    let mut misplaced = Vec::new();
    let mut mentioned = Vec::new();
    let mut unreadable = None;
    labels.retain(|label| {
        audit.mention(label);
        if can_be_filled(&structure, label) {
            return true;
        }
        // A name inside a longer JSON text is only talked about, as in a
        // comment that is being posted, and goes out as written. Anywhere else
        // the program meant the key, and the site would get its name instead.
        let in_head = named_in_head(&target, &parts.headers, label);
        let whole_value = is_json_string_value(&body, label);
        if whole_value && keyless_body && !in_head {
            unreadable.get_or_insert_with(|| label.clone());
        } else if in_head || whole_value {
            misplaced.push((label.clone(), Cause::NoPlace));
        } else if json_string_texts(&body).any(|text| super::audit::mentions_inside(text, label)) {
            mentioned.push(label.clone());
        }
        false
    });
    if let Some((label, cause)) = misplaced.first() {
        let mut refusal = Refusal::for_label(cause.reason(), label);
        refusal.unfilled = misplaced;
        return Err(refusal);
    }
    if let Some(label) = unreadable {
        return Err(Refusal::for_label(Reason::BodyInvalid, &label));
    }
    drop(structure);
    let mut budget = state.approvals.budget();
    // Finish verified TLS before any releasing call. Approval waits check or
    // renew the connection before each further ask, because every ask can
    // release a key: the target must then be ready to take the request.
    let upstream = ReadyUpstream::new(connect_upstream(authority, state, ws).await?);
    #[cfg(unix)]
    let mut restarted = state.prime_saved(authority, &labels).await?;
    let mut unsettled = Unsettled::new(state, &authority.host, labels.clone());
    // Set once a key that a header or the target needs can't be filled in.
    let refusing = AtomicBool::new(false);
    let mut pending = futures_util::stream::FuturesUnordered::new();
    for label in &labels {
        let addressed = &addressed;
        let upstream = &upstream;
        let approval_metadata = &unsettled.approvals;
        let refusing = &refusing;
        let (target, headers) = (&target, &parts.headers);
        pending.push(async move {
            let answer = state
                .approvals
                .use_planned_with_metadata(
                    label,
                    addressed,
                    |location| {
                        // Don't ask a person about a request that is
                        // refused anyway.
                        if refusing.load(Ordering::Acquire) {
                            return Err(crate::secret::requests::UseError::Cancelled);
                        }
                        plan_location(
                            label,
                            location,
                            addressed,
                            authority,
                            target,
                            headers,
                            location_body,
                        )
                    },
                    |key| {
                        state
                            .install(label, key)
                            .map_err(|_| key_not_installed(label, key))
                    },
                    |needed| async move {
                        let renewed = upstream
                            .renew(needed, Upstream::is_closed, || {
                                connect_upstream(authority, state, ws)
                            })
                            .await
                            .map_err(|_| crate::secret::requests::UseError::HostNotReached)?;
                        if renewed {
                            state.approvals.activity().record_activity();
                        }
                        Ok(())
                    },
                    |metadata| {
                        let mut entries = approval_metadata
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        match metadata {
                            Some(metadata) => entries.insert(label.clone(), metadata),
                            None => entries.remove(label),
                        };
                    },
                )
                .await;
            (label, answer)
        });
    }
    let mut rules = Vec::new();
    let mut materials = Vec::new();
    let mut unfilled = Vec::new();
    while !pending.is_empty() {
        // The refusal names every key that the vault can't fill in, so it waits
        // for the vault's answers, but never for a person's.
        if refusing.load(Ordering::Acquire) {
            let waiting = unsettled
                .approvals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if unsettled
                .labels
                .iter()
                .all(|label| waiting.contains_key(label))
            {
                break;
            }
        }
        let (label, answer) = tokio::select! {
            biased;
            () = budget.expired() => {
                if refusing.load(Ordering::Acquire) {
                    break;
                }
                let metadata = unsettled.approvals.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let label = unsettled.labels.first().map(String::as_str).unwrap_or("");
                unsettled.refused = Some(label.to_owned());
                return Ok(not_approved(label, &authority.host, state, Reason::ApprovalPendingAtDeadline, "pending_at_deadline", metadata.get(label)));
            },
            result = pending.next() => result.ok_or_else(fail)?,
            // Look again whether the rest now waits for a person.
            () = tokio::time::sleep(std::time::Duration::from_millis(20)),
                if refusing.load(Ordering::Acquire) => continue,
        };
        unsettled.labels.retain(|name| name != label);
        if let Ok(crate::secret::UseAnswer::NotFound(reason)) = answer {
            let cause = Cause::not_found(reason, state.vault_port(authority.port));
            unfilled.push((label.clone(), cause));
            if named_in_head(&target, &parts.headers, label) {
                refusing.store(true, Ordering::Release);
            }
            continue;
        }
        if refusing.load(Ordering::Acquire) {
            continue;
        }
        let answer = match answer {
            Ok(answer) => answer,
            Err(crate::secret::requests::UseError::StillOpen { .. }) => {
                unsettled.labels.push(label.clone());
                unsettled.refused = Some(label.clone());
                let metadata = unsettled
                    .approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                return Ok(not_approved(
                    label,
                    &authority.host,
                    state,
                    Reason::ApprovalPendingAtDeadline,
                    "pending_at_deadline",
                    metadata.get(label),
                ));
            }
            Err(
                reason @ (crate::secret::requests::UseError::Declined
                | crate::secret::requests::UseError::Expired
                | crate::secret::requests::UseError::Cancelled
                | crate::secret::requests::UseError::Unavailable),
            ) => {
                let metadata = unsettled
                    .approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (log_reason, outcome) = match reason {
                    crate::secret::requests::UseError::Declined => {
                        (Reason::ApprovalDeclined, "declined")
                    }
                    crate::secret::requests::UseError::Expired => {
                        (Reason::ApprovalExpired, "expired")
                    }
                    crate::secret::requests::UseError::Cancelled => {
                        (Reason::ApprovalWithdrawn, "withdrawn")
                    }
                    _ => (Reason::ApprovalNotGranted, "not_granted"),
                };
                return Ok(not_approved(
                    label,
                    &authority.host,
                    state,
                    log_reason,
                    outcome,
                    metadata.get(label),
                ));
            }
            Err(crate::secret::requests::UseError::InvalidPlan(_)) => {
                return Err(Refusal::for_label(Reason::LocationMismatch, label))
            }
            Err(crate::secret::requests::UseError::KeyNotUsable) => {
                return Err(Refusal::for_label(Reason::MaterialInvalid, label))
            }
            Err(crate::secret::requests::UseError::KeyTooShort) => {
                return Err(Refusal::for_label(Reason::MaterialTooShort, label))
            }
            Err(crate::secret::requests::UseError::HostNotReached) => {
                return Err(Refusal::for_label(Reason::UpstreamConnect, label))
            }
            Err(crate::secret::requests::UseError::NotReleased) => {
                return Err(Refusal::vault_unavailable(label, "approval_required"))
            }
            Err(_) => {
                let metadata = unsettled
                    .approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(label)
                    .cloned();
                if let Some(approval) = metadata {
                    let mut refusal = Refusal::for_label(Reason::ApprovalNotGranted, label);
                    refusal.approval = Some(approval);
                    refusal.outcome = Some("not_granted");
                    return Err(refusal);
                }
                return Err(Refusal::for_label(Reason::VaultUnavailable, label));
            }
        };
        match answer {
            crate::secret::UseAnswer::Released(released) => {
                #[cfg(unix)]
                restarted.released(label);
                let (location, material) = released.into_parts();
                let location = secret_rules::location::parse_vault_location(&location)
                    .ok_or_else(|| Refusal::for_label(Reason::LocationMismatch, label))?;
                if opaque_body && matches!(location, Location::Json(_)) {
                    return Err(Refusal::for_label(Reason::LocationMismatch, label));
                }
                // Without a pending card, the vault reveals a deposit location only
                // when releasing its key, so location-dependent refusals can follow that release.
                let rule = secret_rules::location::LabelRule {
                    label: label.to_string(),
                    host: authority.host.clone(),
                    port: authority.port,
                    path_prefix: addressed.path.clone(),
                    location,
                };
                let headers = parts
                    .headers
                    .iter()
                    .map(|(n, v)| HeaderField::value(n.as_str(), v.as_bytes()))
                    .collect();
                let view =
                    RequestView::new(&target, headers).with_body(location_body.unwrap_or_default());
                let dummy = [(label.to_string(), b"proxy-planning-value-0000".to_vec())];
                let plan = evaluate_request_with_connect(
                    &view,
                    authority,
                    std::slice::from_ref(&rule),
                    &dummy,
                );
                if !plan.substituted() {
                    return Err(Refusal::for_label(Reason::LocationMismatch, label));
                }
                check_admissible(material.expose(), label, &rule.location)
                    .map_err(|refusal| Refusal::for_label(material_reason(refusal), label))?;
                state
                    .install(label, material.expose())
                    .map_err(|_| Refusal::for_label(Reason::MaterialInstall, label))?;
                state.key_released(label, &authority.host);
                rules.push(rule);
                materials.push(Some(material));
            }
            crate::secret::UseAnswer::Failed(fault) if fault.too_many_open() => {
                let mut refusal = Refusal::for_label(Reason::TooManyOpen, label);
                refusal.unfilled = vec![(label.clone(), Cause::TooManyOpen)];
                return Err(refusal);
            }
            crate::secret::UseAnswer::Failed(fault) => {
                return Err(Refusal::vault_unavailable(label, fault.code()))
            }
            _ => {
                return Err(Refusal::vault_unavailable(
                    label,
                    crate::secret::VaultFault::NoRoute.code(),
                ))
            }
        }
    }
    if refusing.load(Ordering::Acquire) {
        unfilled.sort_by_key(|(label, _)| labels.iter().position(|known| known == label));
        let (label, cause) = &unfilled[0];
        let mut refusal = Refusal::for_label(cause.reason(), label);
        refusal.unfilled = unfilled;
        return Err(refusal);
    }
    #[cfg(unix)]
    restarted.finish()?;
    let headers = parts
        .headers
        .iter()
        .map(|(n, v)| HeaderField::value(n.as_str(), v.as_bytes()))
        .collect();
    let view = RequestView::new(&target, headers).with_body(location_body.unwrap_or_default());
    // Use public dummy material only to plan and validate locations. Real vault
    // bytes never enter the rules evaluator's ordinary Vec key copies.
    let dummy: Vec<_> = rules
        .iter()
        .map(|r| (r.label.clone(), b"proxy-planning-value-0000".to_vec()))
        .collect();
    let plan = evaluate_request_with_connect(&view, authority, &rules, &dummy);
    // A released key without a place means that its name would go out instead.
    let unplaced = plan.labels.iter().position(|label| !label.is_substituted());
    if let Some(index) = unplaced {
        let label = &rules[index].label;
        return Err(Refusal::for_label(Reason::LocationMismatch, label));
    }
    if plan.refusal.is_some() {
        return Err(Refusal::new(Reason::LocationMismatch));
    }
    let key_in_body = rules
        .iter()
        .any(|rule| matches!(rule.location, Location::Json(_)));
    if has_json && key_in_body {
        let json: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| Refusal::new(Reason::BodyInvalid))?;
        for rule in &rules {
            if let Location::Json(pointer) = &rule.location {
                if json.pointer(pointer).is_some_and(|v| !v.is_string()) {
                    return Err(Refusal::for_label(Reason::LocationMismatch, &rule.label));
                }
            }
        }
    }
    // Earlier releases belong only to this request and are already spent: any
    // later refusal or deadline drops them without sending or reusing them.
    drop(pending);
    let upstream = upstream.into_inner();
    let http2 = matches!(&upstream, Upstream::Http2(_));
    let response = {
        let _gate = state.material_gate.lock();
        let mut query_edits = Vec::new();
        let mut body_edits = Vec::new();
        let mut header_edits = Vec::new();
        for ((rule, outcome), material) in rules.iter().zip(&plan.labels).zip(&materials) {
            if let LabelOutcome::Substituted {
                byte_start,
                byte_end,
                ..
            } = outcome
            {
                let material = material
                    .as_ref()
                    .ok_or_else(|| Refusal::new(Reason::MaterialInvalid))?;
                // The program chose the word before the key, so it stays.
                let scheme: &[u8] = match &rule.location {
                    Location::Bearer => parts
                        .headers
                        .get("authorization")
                        .and_then(|value| bearer_scheme(value.as_bytes()))
                        .ok_or_else(fail)?,
                    _ => b"",
                };
                let encoded = Zeroizing::new(
                    encode_for_location(material.expose(), &rule.label, &rule.location, scheme)
                        .map_err(|refusal| {
                            Refusal::for_label(material_reason(refusal), &rule.label)
                        })?,
                );
                match &rule.location {
                    Location::Query(_) => query_edits.push((*byte_start, *byte_end, encoded)),
                    Location::Json(_) => body_edits.push((*byte_start, *byte_end, encoded)),
                    Location::Header(name) => header_edits.push((name.clone(), encoded)),
                    Location::Bearer => header_edits.push(("authorization".to_owned(), encoded)),
                }
            }
        }
        drop(view);
        super::request_headers::drop_other_forms(&mut parts.headers);
        if state.holds_a_key() {
            super::request_headers::drop_parts(&mut parts.headers);
        }
        if plan
            .labels
            .iter()
            .any(|outcome| matches!(outcome, LabelOutcome::Substituted { .. }))
        {
            super::request_headers::drop_other_paths(&mut parts.headers);
        }
        for (name, bytes) in header_edits {
            let name =
                hyper::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| fail())?;
            let mut value =
                hyper::header::HeaderValue::from_maybe_shared(super::secret_bytes(bytes))
                    .map_err(|_| fail())?;
            value.set_sensitive(true);
            parts.headers.insert(name, value);
        }
        let mut wire_target = apply_edits(target.as_bytes(), &mut query_edits)?;
        if let Ok(normalized) =
            normalize_request_target(target.split('?').next().unwrap_or(&target))
        {
            let query = wire_target
                .iter()
                .position(|c| *c == b'?')
                .map(|i| Zeroizing::new(wire_target[i..].to_vec()));
            wire_target = Zeroizing::new(normalized.wire);
            if let Some(query) = query {
                wire_target.extend_from_slice(&query);
            }
        }
        parts.uri = hyper::Uri::from_maybe_shared(super::secret_bytes(Zeroizing::new(
            wire_target.to_vec(),
        )))
        .map_err(|_| fail())?;
        parts.headers.remove("proxy-authorization");
        parts.headers.insert(
            "accept-encoding",
            hyper::header::HeaderValue::from_static("identity"),
        );
        parts.headers.remove("sec-websocket-extensions");
        super::response::strip_hop_headers(&mut parts.headers, ws);
        // Routing belongs to CONNECT, never to a client-nominated hop header or
        // the presence of a Host field on the downstream HTTP version.
        parts.headers.insert(
            "host",
            hyper::header::HeaderValue::from_str(&authority.authority()).map_err(|_| fail())?,
        );
        let outbound_body: Body = if has_json {
            let rewritten = apply_edits(&body, &mut body_edits)?;
            parts.headers.insert(
                "content-length",
                hyper::header::HeaderValue::from_str(&rewritten.len().to_string())
                    .map_err(|_| fail())?,
            );
            full(super::secret_bytes(rewritten))
        } else if let Some(overflow) = overflow {
            replay_prefix(body, overflow, incoming)
        } else {
            incoming
                .map_err(|_| super::response::io_error())
                .boxed_unsync()
        };
        let mut outbound = Request::from_parts(parts, outbound_body);
        if http2 {
            let host = authority.authority();
            let mut uri = Zeroizing::new(Vec::with_capacity(8 + host.len() + wire_target.len()));
            uri.extend_from_slice(b"https://");
            uri.extend_from_slice(host.as_bytes());
            uri.extend_from_slice(&wire_target);
            *outbound.uri_mut() =
                hyper::Uri::from_maybe_shared(super::secret_bytes(uri)).map_err(|_| fail())?;
            *outbound.version_mut() = Version::HTTP_2;
        } else {
            *outbound.version_mut() = Version::HTTP_11;
        }
        #[cfg(any(test, feature = "test-support"))]
        state.headers_sensitive.store(
            !plan.header_edits.is_empty()
                && plan.header_edits.iter().all(|edit| {
                    outbound
                        .headers()
                        .get(edit.name.as_str())
                        .is_some_and(|value| value.is_sensitive())
                }),
            Ordering::Release,
        );
        if state.stopped.load(Ordering::Acquire) {
            return Err(Refusal::new(Reason::Stopped));
        }
        if !state.generation_valid() {
            return Err(Refusal::new(Reason::GenerationInvalid));
        }
        #[cfg(unix)]
        for (rule, outcome) in rules.iter().zip(&plan.labels) {
            if outcome.is_substituted() {
                state.note_dispatch(
                    authority,
                    super::CredentialSelector::Saved {
                        label: rule.label.clone(),
                        target: addressed.clone(),
                    },
                )?;
            }
        }
        audit
            .decide(&rules, &plan.labels)
            .map_err(|label| Refusal::for_label(Reason::AuditFailed, &label))?;
        if state.stopped.load(Ordering::Acquire) {
            return Err(Refusal::new(Reason::Stopped));
        }
        if !state.generation_valid() {
            return Err(Refusal::new(Reason::GenerationInvalid));
        }
        let response = upstream.send(outbound);
        drop(materials);
        response
    };
    let response = response
        .await
        .map_err(|_| Refusal::new(Reason::UpstreamSend))?;
    // The site answered, so the request reached it. Record this before the
    // command can see the answer and end.
    for (rule, outcome) in rules.iter().zip(&plan.labels) {
        if matches!(outcome, LabelOutcome::Substituted { .. }) {
            state.key_filled(&rule.label, &authority.host);
        }
    }
    for (label, cause) in &unfilled {
        state.key_unfilled(label, &authority.host, *cause, true);
    }
    for label in &mentioned {
        state.key_mentioned(label, &authority.host);
    }
    super::response::forward(response, state.clone(), client_upgrade, lease)
        .await
        .map_err(|_| Refusal::new(Reason::ResponseInvalid))
}

/// Only the length rule has its own reason: it is the one that the person can
/// act on, with a longer key.
fn material_reason(refusal: MaterialRefusal) -> Reason {
    match refusal {
        MaterialRefusal::TooShort => Reason::MaterialTooShort,
        MaterialRefusal::Empty
        | MaterialRefusal::SubstringOfPlaceholder
        | MaterialRefusal::NonVisibleHeaderByte => Reason::MaterialInvalid,
    }
}

/// Why the proxy couldn't prepare to hide this key. Asks the rules that apply
/// to every location, because a key is hidden before its location is known.
fn key_not_installed(label: &str, key: &[u8]) -> crate::secret::requests::UseError {
    match check_admissible(key, label, &Location::Query(String::new())) {
        Err(MaterialRefusal::TooShort) => crate::secret::requests::UseError::KeyTooShort,
        _ => crate::secret::requests::UseError::KeyNotUsable,
    }
}

fn not_approved(
    label: &str,
    host: &str,
    state: &State,
    reason: Reason,
    outcome: &'static str,
    approval: Option<&crate::secret::requests::ApprovalMetadata>,
) -> Response<Body> {
    let (bytes, refusal) = match scrubbed_refusal_body(state, reason, label, host) {
        Ok(bytes) => {
            let mut refusal = Refusal::for_label(reason, label);
            refusal.approval = approval.cloned();
            refusal.outcome = Some(outcome);
            (bytes, refusal)
        }
        Err(_) => (
            Bytes::from(refusal_line(Reason::ScrubFailed, "", "")),
            Refusal::for_label(Reason::ScrubFailed, label),
        ),
    };
    let mut response = Response::new(full(bytes));
    response.extensions_mut().insert(refusal);
    *response.status_mut() = hyper::StatusCode::FORBIDDEN;
    response
}

fn plan_location(
    label: &str,
    token: &str,
    addressed: &crate::secret::ApiKeyTarget,
    authority: &ConnectAuthority,
    target: &str,
    headers: &hyper::HeaderMap,
    body: Option<&[u8]>,
) -> Result<(), crate::secret::requests::UseError> {
    use crate::secret::requests::UseError;

    let location = secret_rules::location::parse_vault_location(token)
        .ok_or(UseError::InvalidPlan("unknown location"))?;
    if let Location::Json(pointer) = &location {
        let body = body.ok_or(UseError::InvalidPlan("opaque request body"))?;
        let value: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| UseError::InvalidPlan("body is not JSON"))?;
        if value
            .pointer(pointer)
            .is_some_and(|value| !value.is_string())
        {
            return Err(UseError::InvalidPlan("JSON value is not a string"));
        }
    }
    let rule = secret_rules::location::LabelRule {
        label: label.into(),
        host: authority.host.clone(),
        port: authority.port,
        path_prefix: addressed.path.clone(),
        location,
    };
    let headers = headers
        .iter()
        .map(|(n, v)| HeaderField::value(n.as_str(), v.as_bytes()))
        .collect();
    let view = RequestView::new(target, headers).with_body(body.unwrap_or_default());
    let dummy = [(label.to_owned(), b"proxy-planning-value-0000".to_vec())];
    if evaluate_request_with_connect(&view, authority, &[rule], &dummy).substituted() {
        Ok(())
    } else {
        Err(UseError::InvalidPlan(
            "placeholder is not in the key's place",
        ))
    }
}

pub(super) fn body_buffer(_has_json: bool) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(Vec::new())
}

async fn buffer_json(
    incoming: &mut Incoming,
) -> Result<(Zeroizing<Vec<u8>>, Option<Bytes>), Refusal> {
    const LIMIT: usize = 1024 * 1024;
    let mut body = body_buffer(true);
    while let Some(frame) = incoming.frame().await {
        let frame = frame.map_err(|_| Refusal::new(Reason::BodyInvalid))?;
        if frame.is_trailers() {
            return Err(Refusal::new(Reason::BodyInvalid));
        }
        if let Ok(data) = frame.into_data() {
            let inspected = data.len().min(LIMIT - body.len());
            let next_len = body.len() + inspected;
            if next_len > body.capacity() {
                let mut grown = Zeroizing::new(Vec::with_capacity(next_len.next_power_of_two()));
                grown.extend_from_slice(&body);
                body = grown;
            }
            body.extend_from_slice(&data[..inspected]);
            if inspected < data.len() {
                return Ok((body, Some(data.slice(inspected..))));
            }
        }
    }
    Ok((body, None))
}

fn replay_prefix(prefix: Zeroizing<Vec<u8>>, overflow: Bytes, incoming: Incoming) -> Body {
    let first = [super::secret_bytes(prefix), overflow].map(|bytes| Ok(Frame::data(bytes)));
    let rest =
        BodyStream::new(incoming).map(|frame| frame.map_err(|_| super::response::io_error()));
    StreamBody::new(futures_util::stream::iter(first).chain(rest)).boxed_unsync()
}

fn apply_edits(
    input: &[u8],
    edits: &mut [(usize, usize, Zeroizing<Vec<u8>>)],
) -> Result<Zeroizing<Vec<u8>>, Refusal> {
    edits.sort_by_key(|e| e.0);
    let capacity = input.len() + edits.iter().map(|e| e.2.len()).sum::<usize>();
    let mut out = Zeroizing::new(Vec::with_capacity(capacity));
    let mut cursor = 0;
    for (start, end, value) in edits {
        if *start < cursor || *start > *end || *end > input.len() {
            return Err(Refusal::new(Reason::InvalidRequest));
        }
        out.extend_from_slice(&input[cursor..*start]);
        out.extend_from_slice(value);
        cursor = *end;
    }
    out.extend_from_slice(&input[cursor..]);
    Ok(out)
}

pub(super) enum Upstream {
    Http1(hyper::client::conn::http1::SendRequest<Body>),
    Http2(hyper::client::conn::http2::SendRequest<Body>),
}

/// How old a connection may be when an ask can release a key. The connection
/// closes after 30 idle seconds, and one ask can take 15 seconds, so half of
/// that time keeps it open until the key arrives.
const READY_AGE: std::time::Duration = std::time::Duration::from_secs(15);

/// The one connection a request will use, shared by all of its keys.
struct ReadyUpstream<C>(tokio::sync::Mutex<(C, tokio::time::Instant)>);

impl<C> ReadyUpstream<C> {
    fn new(connection: C) -> Self {
        Self(tokio::sync::Mutex::new((
            connection,
            tokio::time::Instant::now(),
        )))
    }

    /// Open another connection if the current one can't be used, and say
    /// whether it did.
    async fn renew<Fut: std::future::Future<Output = Result<C, Refusal>>>(
        &self,
        needed: crate::secret::requests::Connection,
        closed: impl Fn(&C) -> bool,
        open: impl FnOnce() -> Fut,
    ) -> Result<bool, Refusal> {
        let mut current = self.0.lock().await;
        if needed == crate::secret::requests::Connection::Fresh
            && !closed(&current.0)
            && current.1.elapsed() < READY_AGE
        {
            return Ok(false);
        }
        *current = (open().await?, tokio::time::Instant::now());
        Ok(true)
    }

    fn into_inner(self) -> C {
        self.0.into_inner().0
    }
}

pub(super) type Reply = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Response<Incoming>, hyper::Error>> + Send>,
>;

impl Upstream {
    fn is_closed(&self) -> bool {
        match self {
            Self::Http1(sender) => sender.is_closed(),
            Self::Http2(sender) => sender.is_closed(),
        }
    }

    pub(super) fn http2(&self) -> bool {
        matches!(self, Self::Http2(_))
    }

    pub(super) fn send(self, request: Request<Body>) -> Reply {
        match self {
            Self::Http1(mut sender) => {
                let response = sender.send_request(request);
                Box::pin(async move {
                    let response = response.await;
                    drop(sender);
                    response
                })
            }
            Self::Http2(mut sender) => {
                let response = sender.send_request(request);
                Box::pin(async move {
                    let response = response.await;
                    drop(sender);
                    response
                })
            }
        }
    }
}

pub(super) async fn connect_upstream(
    authority: &ConnectAuthority,
    state: &State,
    websocket: bool,
) -> Result<Upstream, Refusal> {
    let socket = tokio::time::timeout(state.idle_timeout(), state.upstream_socket(authority))
        .await
        .map_err(|_| Refusal::new(Reason::UpstreamConnectTimeout))?
        .map_err(|_| Refusal::new(Reason::UpstreamConnect))?;
    let socket = super::limits::IdleIo::new(socket, state.idle_timeout());
    let mut config = state.upstream.clone();
    config.alpn_protocols = if websocket {
        vec![b"http/1.1".to_vec()]
    } else {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    };
    let name =
        rustls::pki_types::ServerName::try_from(super::network_host(&authority.host).to_owned())
            .map_err(|_| Refusal::new(Reason::UpstreamTls))?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, socket)
        .await
        .map_err(|_| Refusal::new(Reason::UpstreamTls))?;
    if tls.get_ref().1.alpn_protocol() == Some(b"h2") {
        let (sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .map_err(|_| Refusal::new(Reason::UpstreamHttp))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(Upstream::Http2(sender))
    } else {
        let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|_| Refusal::new(Reason::UpstreamHttp))?;
        tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
        });
        Ok(Upstream::Http1(sender))
    }
}

#[cfg(test)]
mod ready_upstream_tests {
    use super::*;
    use crate::secret::requests::Connection;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_can_close_before_the_key_arrives_is_replaced() {
        let slot = ReadyUpstream::new(0);
        let renew = |needed, closed: bool, next: i32| {
            slot.renew(needed, move |_| closed, move || async move { Ok(next) })
        };
        // Asking every two seconds doesn't open a connection each time.
        for _ in 0..7 {
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(!renew(Connection::Fresh, false, 9).await.ok().unwrap());
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(renew(Connection::Fresh, false, 1).await.ok().unwrap());
        assert!(!renew(Connection::Fresh, false, 9).await.ok().unwrap());
        assert!(renew(Connection::Fresh, true, 2).await.ok().unwrap());
        assert!(renew(Connection::New, false, 3).await.ok().unwrap());
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(renew(Connection::Fresh, false, 4).await.ok().unwrap());
        assert_eq!(slot.into_inner(), 4);
    }
}
