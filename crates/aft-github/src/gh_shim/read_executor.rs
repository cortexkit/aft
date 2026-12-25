//! Encode and decode the draft github_read contract pinned by Plexus's build.

use super::*;
use std::time::Instant;

const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(200)];

pub(super) fn execute_read(
    context: &ExecutionContext<'_>,
    request: &ReadRequest,
) -> Result<ReadReply, ReadError> {
    execute_read_with_clock(
        context,
        request,
        &mut |request, budget| relay_client::read_request(context.relay, request, budget),
        &mut Instant::now,
        &mut std::thread::sleep,
    )
}

/// Only the ticket and a validated read request cross the daemon boundary.
/// Plexus chooses the bot from the stamped route, never from the request body.
#[cfg(test)]
pub(super) fn execute_read_with(
    context: &ExecutionContext<'_>,
    request: &ReadRequest,
    send: &mut impl FnMut(&Value) -> Result<Value, String>,
) -> Result<ReadReply, ReadError> {
    execute_read_with_clock(
        context,
        request,
        &mut |request, _| send(request),
        &mut Instant::now,
        &mut std::thread::sleep,
    )
}

pub(super) fn execute_read_with_clock(
    context: &ExecutionContext<'_>,
    request: &ReadRequest,
    send: &mut impl FnMut(&Value, Duration) -> Result<Value, String>,
    now: &mut impl FnMut() -> Instant,
    sleep: &mut impl FnMut(Duration),
) -> Result<ReadReply, ReadError> {
    let wire = wire_request(&context.binding.repo, request).map_err(ReadError::Refused)?;
    let value =
        serde_json::to_value(&wire).map_err(|error| ReadError::Refused(error.to_string()))?;
    let deadline = now() + relay_client::read_request_budget(context.relay);
    let mut retries = 0;
    loop {
        // Every attempt uses the normal relay/broker admission path, so retries
        // consume the same command read budget instead of bypassing its limits.
        let reply = send(&value, deadline.saturating_duration_since(now())).map_err(|error| {
            ReadError::Refused(format!("governed read transport failed: {error}"))
        })?;
        match decode_reply(&wire, &reply) {
            Err(error @ ReadError::Retryable { .. }) if retries < RETRY_DELAYS.len() => {
                let delay = RETRY_DELAYS[retries];
                if now() + delay >= deadline {
                    return Err(error);
                }
                sleep(delay);
                if now() >= deadline {
                    return Err(error);
                }
                retries += 1;
            }
            result => return result,
        }
    }
}

pub(super) fn wire_request(repository: &str, request: &ReadRequest) -> Result<WireRequest, String> {
    let wire = unchecked_wire_request(repository, request)?;
    wire.validate()?;
    Ok(wire)
}

/// Build the wire form without the contract check. Never send the result
/// before `validate` has accepted it.
pub(super) fn unchecked_wire_request(
    repository: &str,
    request: &ReadRequest,
) -> Result<WireRequest, String> {
    let repository = repository.to_string();
    Ok(match request {
        ReadRequest::Get { path, accept } => {
            let (endpoint, encoded_query) = path.split_once('?').unwrap_or((path, ""));
            let root = format!("/repos/{repository}");
            let relative = if endpoint == root {
                ""
            } else {
                let prefix = format!("{root}/");
                endpoint.strip_prefix(&prefix).ok_or_else(|| format!("worker API reads are bound to {root}; no other repository or URL is allowed"))?
            };
            // A trailing slash is not the root spelling. Only the exact root
            // endpoint becomes the empty path admitted by the read contract.
            if relative.is_empty() && endpoint != root {
                return Err("a lone / is not a repository-relative path".into());
            }
            let mut query = BTreeMap::new();
            for (key, value) in url::form_urlencoded::parse(encoded_query.as_bytes()) {
                if key.is_empty() || query.insert(key.into_owned(), value.into_owned()).is_some() {
                    return Err(
                        "worker GET query must be a flat object with unique non-empty keys".into(),
                    );
                }
            }
            let accept = match accept.as_deref() {
                None => Accept::Json,
                Some("raw") => Accept::Raw,
                Some("diff") => Accept::Diff,
                Some("patch") => Accept::Patch,
                _ => return Err("unsupported worker read Accept type".into()),
            };
            WireRequest::Get {
                repository,
                args: GetArgs {
                    path: relative.into(),
                    query,
                    accept,
                },
            }
        }
        ReadRequest::Search {
            action,
            query,
            page,
            per_page,
        } => {
            let args = SearchArgs {
                q: query.clone(),
                page: Some(*page),
                per_page: Some(*per_page),
            };
            match action.as_str() {
                "github.search.code" => WireRequest::Code { repository, args },
                "github.search.issues" => WireRequest::Issues { repository, args },
                _ => return Err(format!("unsupported worker search action {action}")),
            }
        }
        ReadRequest::JobLog { job_id, range } => WireRequest::JobLog {
            repository,
            args: LogArgs {
                job_id: *job_id,
                offset: range.as_ref().map(|range| range.offset),
                length: range.as_ref().map(|range| range.length),
            },
        },
    })
}

/// The refusal of a repository read that no rule covers. GitHub takes branch
/// names with a plain slash, so when that spelling of the same read would be
/// accepted, the text says so. It names the path only: the query may hold
/// search text.
pub(super) fn uncovered_read_text(repository: &str, args: &GetArgs) -> String {
    let path = &args.path;
    if has_encoded_slash(path) {
        let plain = WireRequest::Get {
            repository: repository.into(),
            args: GetArgs {
                path: path.replace("%2F", "/").replace("%2f", "/"),
                ..args.clone()
            },
        };
        let accepted = plain.validate().is_ok()
            && serde_json::to_value(&plain).is_ok_and(|request| {
                matches!(vocabulary::read_request_digest(&request), Ok(Some(_)))
            });
        if accepted {
            return format!("AFT can't send this GitHub read: write the slash in `{path}` as it is, not as %2F.");
        }
    }
    format!("AFT can't send this GitHub read: `{path}` isn't among the reads that workers may do. Trying again won't help.")
}

fn malformed(code: &str, reason: impl std::fmt::Display) -> ReadError {
    ReadError::Refused(format!(
        "malformed Plexus github_read reply (code {code}): {reason}"
    ))
}

/// Whether a Plexus `github_read` reply is a refusal. The tool reply wraps the
/// facade object with `isError`; Plexus's lean replies are the bare facade
/// object, where the `error` member alone marks a refusal. A reply carrying
/// both `result` and `error` is still refused as ambiguous by the caller.
fn reply_is_error(value: &Value) -> Result<bool, ReadError> {
    match value.get("isError") {
        Some(flag) => flag
            .as_bool()
            .ok_or_else(|| malformed("missing", "isError must be a boolean")),
        None => Ok(value.get("error").is_some()),
    }
}

#[cfg(test)]
mod digest_reply_tests {
    use super::*;

    #[test]
    fn plexus_github_read_digest_reply_vectors() {
        let matching: Value = serde_json::from_str(include_str!(
            "../../fixtures/test-vectors/plexus-action-digest-replies/github-read-matching.json"
        ))
        .unwrap();
        let request = wire_request(
            "org/repo",
            &ReadRequest::Get {
                path: "/repos/org/repo".into(),
                accept: None,
            },
        )
        .unwrap();
        let reply = decode_reply(&request, &matching["reply"]).unwrap();
        assert_eq!(reply.bytes().unwrap(), br#"{"ok":true}"#);
        assert_eq!(reply.next_page(), None);

        let mismatching: Value = serde_json::from_str(include_str!(
            "../../fixtures/test-vectors/plexus-action-digest-replies/github-read-mismatching.json"
        ))
        .unwrap();
        let Err(ReadError::Refused(text)) = decode_reply(&request, &mismatching["reply"]) else {
            panic!("a mismatch must be a permanent refusal");
        };
        assert_eq!(text, "read_dispatch_failed: the GitHub read was not sent, and trying again won't help (action_digest_unsupported)");
    }

    #[test]
    fn a_read_without_a_matching_rule_is_refused_by_path_and_never_by_query() {
        let request = wire_request(
            "org/repo",
            &ReadRequest::Get {
                path: "/repos/org/repo/issues/42?labels=private-text".into(),
                accept: None,
            },
        )
        .unwrap();
        let refusal = |error: Value| match decode_reply(&request, &json!({"error": error})) {
            Err(ReadError::Refused(text)) => text,
            _ => panic!("the relay's refusal must be permanent"),
        };
        assert_eq!(
            refusal(json!({
                "code": "action_digest_unsupported",
                "transmission": "not_sent",
                "reason": "no_matching_read"
            })),
            "AFT can't send this GitHub read: `issues/42` isn't among the reads that workers may do. Trying again won't help."
        );
        assert_eq!(
            refusal(json!({
                "code": "action_digest_unsupported",
                "transmission": "sent",
                "reason": "no_matching_read"
            })),
            "malformed Plexus github_read reply (code action_digest_unsupported): unexpected transmission"
        );
    }

    #[test]
    fn an_encoded_slash_is_named_only_when_a_plain_one_would_be_accepted() {
        let long = format!("branches/{}%2Fx", "a".repeat(256));
        let diff = ["-H", "Accept: application/vnd.github.diff"];
        let cases: [(&str, &[&str], bool); 8] = [
            ("branches/feature%2Fx", &[], true),
            ("branches/feature%2fx", &[], true),
            ("compare/main...feature%2Fx", &[], true),
            ("git/ref/heads%2Fx", &[], true),
            ("contents/..%2Fx", &[], false),
            ("contents/a%2F%2Fb", &[], false),
            (&long, &[], false),
            // A diff is limited to two segments, so a plain slash fails as well.
            ("compare/main...feature%2Fx", &diff, false),
        ];
        for (path, options, plain_slash_works) in cases {
            let endpoint = format!("/repos/org/repo/{path}?path=private-text");
            let argv: Vec<OsString> = ["api", endpoint.as_str()]
                .iter()
                .chain(options)
                .map(OsString::from)
                .collect();
            // The path check refuses most of these before anything is sent. The
            // others reach the relay, which finds no rule for them.
            let text = match plan(&argv, "org/repo") {
                Err(text) => text,
                Ok(plan) => {
                    let request = wire_request("org/repo", &plan.api.unwrap()).unwrap();
                    let reply = json!({"error": {
                        "code": "action_digest_unsupported",
                        "transmission": "not_sent",
                        "reason": "no_matching_read"
                    }});
                    match decode_reply(&request, &reply) {
                        Err(ReadError::Refused(text)) => text,
                        _ => panic!("the relay's refusal must be permanent"),
                    }
                }
            };
            let expected = if plain_slash_works {
                format!("AFT can't send this GitHub read: write the slash in `{path}` as it is, not as %2F.")
            } else {
                format!("AFT can't send this GitHub read: `{path}` isn't among the reads that workers may do. Trying again won't help.")
            };
            assert_eq!(text, expected);
        }
        let plain = [
            OsString::from("api"),
            "/repos/org/repo/contents/../x".into(),
        ];
        assert_eq!(
            plan(&plain, "org/repo").unwrap_err(),
            "path must be repository-relative; only the empty string names the repository root"
        );
    }
}

pub(super) fn decode_reply(request: &WireRequest, value: &Value) -> Result<ReadReply, ReadError> {
    let is_error = reply_is_error(value)?;
    if is_error {
        if value.get("result").is_some() {
            return Err(malformed("ambiguous", "error reply also contains result"));
        }
        let error = value
            .get("error")
            .ok_or_else(|| malformed("missing", "error member is absent"))?;
        let code = error["code"]
            .as_str()
            .ok_or_else(|| malformed("missing", "error.code must be a string"))?;
        let transmission = error
            .get("transmission")
            .or_else(|| {
                error
                    .get("outcome")
                    .and_then(|outcome| outcome.get("transmission"))
            })
            .and_then(Value::as_str);
        if code == crate::gh_shim_relay::ACTION_DIGEST_UNSUPPORTED {
            // An older relay sends no reason; its refusals keep the general text.
            let uncovered = match request {
                WireRequest::Get { repository, args }
                    if error["reason"] == crate::gh_shim_relay::REASON_NO_MATCHING_READ =>
                {
                    Some(uncovered_read_text(repository, args))
                }
                _ => None,
            };
            return Err(if transmission != Some("not_sent") {
                malformed(code, "unexpected transmission")
            } else if let Some(text) = uncovered {
                ReadError::Refused(text)
            } else {
                ReadError::Refused(format!("read_dispatch_failed: the GitHub read was not sent, and trying again won't help ({code})"))
            });
        }
        let message = error["message"]
            .as_str()
            .or_else(|| {
                (code == "read_dispatch_failed")
                    .then(|| error["outcome"]["message"].as_str())
                    .flatten()
            })
            .ok_or_else(|| malformed(code, "message must be a string"))?;
        if code == "read_response_invalid" {
            return Err(ReadError::Retryable {
                code: code.into(),
                message: message.into(),
            });
        }
        let transmission =
            transmission.ok_or_else(|| malformed(code, "transmission is missing"))?;
        let known_refusal = matches!(
            code,
            "read_budget_exhausted"
                | "repository_not_visible"
                | "endpoint_not_allowed"
                | "agent_identity_required"
                | "invalid_request"
                | "grant_action_selector"
        );
        // A size refusal can follow a real GitHub response. Reads are safe to
        // narrow and retry even once the request has reached GitHub.
        if (known_refusal && transmission != "not_sent")
            || (code == "response_too_large" && !matches!(transmission, "sent" | "not_sent"))
            || (code == "vendor_error" && transmission != "sent")
            || (matches!(
                code,
                "job_not_finished"
                    | "job_log_unavailable"
                    | "job_log_redirect_refused"
                    | "job_log_read_limit"
                    | "job_log_download_failed"
            ) && transmission != "sent")
            || (code == "read_dispatch_failed"
                && !matches!(transmission, "sent" | "not_sent" | "unknown"))
        {
            return Err(malformed(code, "unexpected transmission"));
        }
        return Err(match code {
            "read_budget_exhausted" => ReadError::Budget { retry_after_ms: error["retry_after_ms"].as_u64().ok_or_else(|| malformed(code, "retry_after_ms must be an unsigned integer"))? },
            "repository_not_visible" => ReadError::Refused(format!("repository is not visible to the scoped bot; the read was not sent: {message}")),
            "endpoint_not_allowed" => {
                let field = error["field"].as_str().ok_or_else(|| malformed(code, "field must be a string"))?;
                ReadError::Refused(format!("worker read endpoint or field {field} is not allowed; the read was not sent: {message}"))
            }
            "response_too_large" => {
                let cap = request.reply_cap_bytes();
                ReadError::ResponseTooLarge(format!(
                    "worker read response exceeds {} MiB; narrow the request: {message}",
                    cap / (1024 * 1024)
                ))
            },
            "agent_identity_required" => ReadError::Refused(format!("worker read requires a bot identity on the stamped route; restart the scoped session: {message}")),
            "invalid_request" | "grant_action_selector" => ReadError::Refused(format!("{code}: {message}")),
            "vendor_error" => {
                let status = error["status"].as_u64().filter(|status| (100..=599).contains(status) && !(200..=299).contains(status)).ok_or_else(|| malformed(code, "invalid HTTP status"))?;
                ReadError::Vendor { status: status as u16, message: message.into() }
            }
            "job_not_finished" | "job_log_unavailable" | "job_log_redirect_refused" | "job_log_read_limit" | "job_log_download_failed" => ReadError::JobLog { code: code.into(), message: message.into() },
            "read_dispatch_failed" => {
                let outcome = &error["outcome"];
                let mut retryable = true;
                for (member, value) in [
                    ("error.retryable", error.get("retryable")),
                    ("error.outcome.retryable", outcome.get("retryable")),
                ] {
                    if let Some(value) = value {
                        retryable &= value.as_bool().ok_or_else(|| {
                            malformed(code, format!("{member} must be a boolean"))
                        })?;
                    }
                }
                // The Plexus read service marks permanent not-sent refusals so
                // callers can stop retrying and see why.
                if retryable {
                    ReadError::Retryable { code: code.into(), message: message.into() }
                } else if outcome["code"] == "bot_permission_not_given" {
                    // Its message says what is missing and who can give it.
                    ReadError::Refused(format!("{code}: {message}"))
                } else if transmission == "not_sent" {
                    let reason = outcome["code"]
                        .as_str()
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or(message);
                    ReadError::Refused(format!(
                        "{code}: the GitHub read was not sent, and trying again won't help ({reason})"
                    ))
                } else {
                    ReadError::Refused(format!("{code}: {message}"))
                }
            }
            _ => malformed(code, "unknown error code"),
        });
    }
    if value.get("error").is_some() {
        return Err(malformed("ambiguous", "success reply also contains error"));
    }
    let result = value
        .get("result")
        .ok_or_else(|| malformed("missing", "result member is absent"))?;
    let decode_error = |error| malformed("success", error);
    let reply = match request {
        WireRequest::Get { args, .. } => {
            require_next_page(result)?;
            let reply: GetReply = serde_json::from_value(result.clone()).map_err(decode_error)?;
            if !(200..=299).contains(&reply.status) {
                return Err(malformed("success", "GET success status is not 2xx"));
            }
            if args.accept != Accept::Json && !reply.body.is_string() {
                return Err(malformed("success", "raw/diff/patch body must be a string"));
            }
            ReadReply::Get(reply)
        }
        WireRequest::Code { args, .. } | WireRequest::Issues { args, .. } => {
            require_next_page(result)?;
            let reply: SearchReply =
                serde_json::from_value(result.clone()).map_err(decode_error)?;
            if reply.items.len() as u64 > args.per_page.unwrap_or(30) {
                return Err(malformed("success", "search returned more than per_page"));
            }
            ReadReply::Search(reply)
        }
        WireRequest::JobLog { args, .. } => {
            let reply: LogReply = serde_json::from_value(result.clone()).map_err(decode_error)?;
            // `offset`, `length` and `total_bytes` count raw log bytes in
            // storage, while `body` is display text: Plexus strips ANSI escape
            // codes, redacts the storage URL and credential, and decodes UTF-8
            // lossily (a multibyte character split by the range edge becomes
            // U+FFFD). So `body.len()` may be smaller or larger than `length`
            // and is never compared with it; only the raw byte range is checked
            // here. The body itself stays bounded by the MAX_JOB_LOG_BYTES check below.
            if reply.length > args.length.unwrap_or(read_contract::MAX_JOB_LOG_BYTES)
                || args.offset.is_some_and(|offset| offset != reply.offset)
                || reply
                    .offset
                    .checked_add(reply.length)
                    .is_none_or(|end| end > reply.total_bytes)
            {
                return Err(malformed(
                    "success",
                    "job log byte range does not match its request",
                ));
            }
            ReadReply::JobLog(reply)
        }
    };
    let size = reply.bytes().map_err(decode_error)?.len();
    let cap = reply.cap_bytes();
    if size as u64 > cap {
        return Err(ReadError::Refused(format!(
            "governed read response is {size} bytes; cap is {cap} bytes ({} MiB); narrow the request",
            cap / (1024 * 1024)
        )));
    }
    Ok(reply)
}

fn require_next_page(result: &Value) -> Result<(), ReadError> {
    if !result
        .get("next_page")
        .is_some_and(|page| page.is_null() || page.as_u64().is_some_and(|page| page > 0))
    {
        return Err(malformed(
            "success",
            "next_page must be a positive integer or null",
        ));
    }
    Ok(())
}
