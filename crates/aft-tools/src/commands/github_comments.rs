use crate::process_spawn::CommandExt as _;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::context::AppContext;
use crate::github_read::{
    discussion_ordinal_for_comment_url, parse_resource, GithubReadSelector, GithubResource,
    GithubResourceKind,
};
use crate::protocol::{RawRequest, Response};

fn safety_notice() -> String {
    match aft_base::host_tool_names::offered_reply_name("aft_safety") {
        Some(safety) => format!(
            "Comments cannot be undone with {safety}; deleting a comment is a deliberate `gh` act."
        ),
        None => "Deleting a comment is a deliberate `gh` act.".into(),
    }
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_comment_undo_advice() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let safety = if bare { "safety" } else { "aft_safety" };
            assert_eq!(super::safety_notice(), format!("Comments cannot be undone with {safety}; deleting a comment is a deliberate `gh` act."), "{catalog}");
        });
    }
}

pub(crate) use crate::github_address::{
    github_resource_not_file_message, is_github_resource_path, reject_github_resource_path,
    GITHUB_RESOURCE_NOT_FILE,
};

pub(crate) fn handle_comment_write(
    req: &RawRequest,
    ctx: &AppContext,
    resource_spelling: &str,
    body: &str,
) -> Response {
    if let Err(response) = require_write_enabled(req, ctx) {
        return response;
    }
    let resource = match parse_base_resource(req, resource_spelling, "write") {
        Ok(resource) => resource,
        Err(response) => return response,
    };
    if let Err(response) = super::edit_approval::comment(&req.id, resource_spelling, body) {
        return response;
    }
    if crate::edit::wants_preview(&req.params) {
        return Response::success(
            &req.id,
            serde_json::json!({
                "resource": resource.base_spelling(),
                "preview_diff": body,
                // GitHub caps a comment body at 65,536 characters, so its diff cannot grow large.
                "metadata": { "diff": crate::edit::build_unbounded_unified_diff(resource_spelling, "", body) },
                "text": body,
            }),
        );
    }
    let working_directory = working_directory(ctx);
    let output = match run_governed_gh(
        ctx,
        req,
        &working_directory,
        &comment_create_args(&resource),
        body,
    ) {
        Ok(output) => output,
        Err(error) => {
            return Response::error(&req.id, "github_write_failed", error);
        }
    };
    if !output.status.success() {
        return gh_failure_response(req, output, "GitHub comment creation failed");
    }
    let comment_url = command_url(&output.stdout);
    let ordinal = comment_url.as_deref().and_then(|url| {
        let completion =
            reread_resource(req, ctx, &resource.base_spelling(), working_directory).ok()?;
        discussion_ordinal_for_comment_url(completion.document.as_ref()?, url)
    });
    let ordinal_line = match ordinal {
        Some(ordinal) => format!("Comment ordinal: {ordinal}"),
        None => "The comment is posted. AFT couldn't read the discussion again, so its number is missing here.".to_string(),
    };
    let mut text = String::new();
    if let Some(url) = &comment_url {
        text.push_str(url);
        text.push('\n');
    }
    text.push_str(&format!("{ordinal_line}\n{}", safety_notice()));
    let mut result = serde_json::json!({
        "resource": resource.base_spelling(),
        "comment_url": comment_url,
        "text": text,
        // GitHub caps a comment body at 65,536 characters, so its diff cannot grow large.
        "metadata": { "diff": crate::edit::build_unbounded_unified_diff(resource_spelling, "", body) },
    });
    if let Some(ordinal) = ordinal {
        result["ordinal"] = serde_json::json!(ordinal);
    }
    Response::success(&req.id, result)
}

pub(crate) fn handle_comment_edit(
    req: &RawRequest,
    ctx: &AppContext,
    resource_spelling: &str,
    match_text: &str,
    replacement: &str,
) -> Response {
    let target = match load_comment_edit_target(req, ctx, resource_spelling) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let (edited_body, replacements) = match apply_comment_match(
        req,
        resource_spelling,
        &target.body,
        match_text,
        replacement,
    ) {
        Ok(result) => result,
        Err(response) => return response,
    };
    if !crate::edit::wants_preview(&req.params) && target.body == edited_body {
        return crate::edit::unchanged_edit_response(&req.id, resource_spelling);
    }
    target.send(req, ctx, resource_spelling, &edited_body, replacements)
}

pub(super) struct CommentEditTarget {
    pub body: String,
    repository: String,
    ordinal: usize,
    comment_url: String,
    comment_id: u64,
    working_directory: PathBuf,
}

pub(super) fn load_comment_edit_target(
    req: &RawRequest,
    ctx: &AppContext,
    resource_spelling: &str,
) -> Result<CommentEditTarget, Response> {
    require_write_enabled(req, ctx)?;
    let resource = parse_resource(resource_spelling)
        .map_err(|error| Response::error(&req.id, "invalid_resource", format!("edit: {error}")))?;
    let Some(selector) = resource.comment_selector.as_ref() else {
        return Err(Response::error(
            &req.id,
            "invalid_request",
            "edit: GitHub comment paths must use issue://N/comments/K or pr://N/comments/K",
        ));
    };
    let Some(ordinal) = selector.single_positive_ordinal() else {
        return Err(Response::error(
            &req.id,
            "invalid_request",
            "edit: GitHub comments support exactly one positive comment ordinal",
        ));
    };
    let base = resource.without_comment_selector();
    let working_directory = working_directory(ctx);
    let completion = reread_resource(req, ctx, &base.base_spelling(), working_directory.clone())?;
    let Some(document) = completion.document else {
        return Err(Response::error(
            &req.id,
            "github_write_failed",
            "GitHub comment editing requires a successful live read",
        ));
    };
    let comment = match crate::github_read::discussion_target_at_ordinal(&document, ordinal) {
        Some(crate::github_read::GithubDiscussionTarget::Comment(comment)) => comment,
        Some(crate::github_read::GithubDiscussionTarget::ReviewThreadComment) => {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                "Pull-request review-thread comments are out of scope; edit a conversation comment instead",
            ));
        }
        Some(crate::github_read::GithubDiscussionTarget::Other) => {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                "The selected discussion ordinal is not an editable conversation comment; review-thread comments are out of scope",
            ));
        }
        None => {
            return Err(Response::error(
                &req.id,
                "invalid_comment_selector",
                format!("Comment ordinal {ordinal} is outside the live discussion"),
            ));
        }
    };
    let comment_url = match comment.url.as_deref() {
        Some(url) => url,
        None => {
            return Err(Response::error(
                &req.id,
                "github_write_failed",
                "The selected GitHub comment has no stable URL for an id-addressed edit",
            ));
        }
    };
    let comment_id = match issue_comment_id(comment_url) {
        Some(id) => id,
        None => {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                "Pull-request review-thread comments are out of scope; the selected URL is not an issue comment",
            ));
        }
    };
    Ok(CommentEditTarget {
        body: comment.body.clone(),
        comment_url: comment_url.to_owned(),
        repository: document.repository,
        ordinal,
        comment_id,
        working_directory,
    })
}

impl CommentEditTarget {
    pub(super) fn snapshot_key(&self) -> PathBuf {
        comment_snapshot_key(&self.repository, self.comment_id)
    }

    pub(super) fn send(
        self,
        req: &RawRequest,
        ctx: &AppContext,
        resource_spelling: &str,
        edited_body: &str,
        replacements: usize,
    ) -> Response {
        let Self {
            body,
            repository,
            ordinal,
            comment_url,
            comment_id,
            working_directory,
        } = self;
        if super::edit_approval::active() {
            let identity = format!("{repository}/{comment_id}:{resource_spelling}");
            if let Err(response) = super::edit_approval::comment(&req.id, &identity, &body) {
                return response;
            }
        }
        if crate::edit::wants_preview(&req.params) {
            return Response::success(
                &req.id,
                serde_json::json!({
                    "resource": resource_spelling,
                    "ordinal": ordinal,
                    "replacements": replacements,
                    "preview_diff": edited_body,
                    // GitHub caps a comment body at 65,536 characters, so its diff cannot grow large.
                    "metadata": { "diff": crate::edit::build_unbounded_unified_diff(resource_spelling, &body, edited_body) },
                    "text": edited_body,
                }),
            );
        }
        if body != edited_body {
            let patch_body = serde_json::json!({ "body": edited_body }).to_string();
            let args = vec![
                "api".to_string(),
                "--method".to_string(),
                "PATCH".to_string(),
                format!("repos/{repository}/issues/comments/{comment_id}"),
                "--input".to_string(),
                "-".to_string(),
            ];
            let output = match run_governed_gh(ctx, req, &working_directory, &args, &patch_body) {
                Ok(output) => output,
                Err(error) => return Response::error(&req.id, "github_write_failed", error),
            };
            if !output.status.success() {
                return gh_failure_response(req, output, "GitHub comment edit failed");
            }
        }

        Response::success(
            &req.id,
            serde_json::json!({
                "resource": resource_spelling,
                "comment_url": comment_url,
                "ordinal": ordinal,
                "replacements": replacements,
                "text": format!("{comment_url}\nComment ordinal: {ordinal}\n{}", safety_notice()),
                "diff": crate::edit::compute_diff_info(&body, edited_body),
                // GitHub caps a comment body at 65,536 characters, so its diff cannot grow large.
                "metadata": { "diff": crate::edit::build_unbounded_unified_diff(resource_spelling, &body, edited_body) },
            }),
        )
    }
}

fn apply_comment_match(
    req: &RawRequest,
    resource: &str,
    source: &str,
    match_text: &str,
    replacement: &str,
) -> Result<(String, usize), Response> {
    let replace_all = req
        .params
        .get("replace_all")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let raw_occurrence = req.params.get("occurrence");
    if replace_all && raw_occurrence.is_some() {
        return Err(Response::error(
            &req.id,
            "invalid_request",
            "edit_match: 'replaceAll' and 'occurrence' are mutually exclusive",
        ));
    }
    let occurrence = match raw_occurrence {
        None => None,
        Some(value) => match value.as_u64() {
            Some(0) | None => {
                return Err(Response::error(
                    &req.id,
                    "invalid_request",
                    "edit_match: 'occurrence' must be a positive integer (1-based)",
                ));
            }
            Some(value) if value - 1 <= usize::MAX as u64 => Some((value - 1) as usize),
            Some(_) => {
                return Err(Response::error(
                    &req.id,
                    "invalid_request",
                    "edit_match: 'occurrence' exceeds the supported range",
                ));
            }
        },
    };
    let matches = crate::fuzzy_match::find_all_fuzzy(source, match_text);
    if matches.is_empty() {
        return Err(Response::error(
            &req.id,
            "match_not_found",
            format!(
                "edit_match: {} not found in {}{}",
                crate::fuzzy_match::describe_searched_text(match_text),
                resource,
                crate::fuzzy_match::render_nearest_miss_detail(source, match_text)
            ),
        ));
    }
    if !replace_all {
        if let Some(index) = occurrence {
            if index >= matches.len() {
                return Err(Response::error(
                    &req.id,
                    "invalid_request",
                    format!(
                        "edit_match: occurrence {} out of range, comment has {} occurrence(s)",
                        index + 1,
                        matches.len()
                    ),
                ));
            }
        }
    }
    if matches.len() > 1 && occurrence.is_none() && !replace_all {
        return Err(Response::error(
            &req.id,
            "ambiguous_match",
            format!(
                "Found {} matches in the comment. Use 'occurrence' (1-based) or 'replaceAll: true'.",
                matches.len()
            ),
        ));
    }

    if replace_all {
        for pair in matches.windows(2) {
            if pair[0].byte_start + pair[0].byte_len > pair[1].byte_start {
                return Err(Response::error(
                    &req.id,
                    "overlapping_edits",
                    "edit: replace_all matches overlap; use a more specific match",
                ));
            }
        }
        let updated = super::edit_match::apply_sorted_non_overlapping_fuzzy_matches(
            source,
            &matches,
            match_text,
            replacement,
            None,
            None,
        )
        .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))?;
        Ok((updated, matches.len()))
    } else {
        let matched = &matches[occurrence.unwrap_or(0)];
        let mut effective = String::with_capacity(replacement.len().saturating_add(1));
        let plan = crate::fuzzy_match::ReindentPlan::new(
            source,
            match_text,
            replacement,
            None,
            std::slice::from_ref(matched),
        );
        super::edit_match::push_fuzzy_replacement(&mut effective, &plan, 0, None)
            .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))?;
        let updated = crate::edit::replace_byte_range(
            source,
            matched.byte_start,
            matched.byte_start + matched.byte_len,
            &effective,
        )
        .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))?;
        Ok((updated, 1))
    }
}

pub(super) fn issue_comment_id(comment_url: &str) -> Option<u64> {
    comment_url
        .split_once("#issuecomment-")
        .and_then(|(_, id)| id.parse().ok())
}

pub(super) fn comment_snapshot_key(repository: &str, comment_id: u64) -> PathBuf {
    // Ordinals can shift as the discussion changes; tags belong to the stable comment ID.
    PathBuf::from(format!("issue://{repository}/comments/{comment_id}"))
}

pub(crate) fn require_write_enabled(req: &RawRequest, ctx: &AppContext) -> Result<(), Response> {
    if ctx.request_force_restrict(&req.id) {
        return Err(Response::error(
            &req.id,
            "github_write_disabled",
            "This session is not allowed to post GitHub comments. Nothing was posted or written locally. Ask the person to provide a session authorized to post if needed.",
        ));
    }
    if !ctx.config().github.write {
        return Err(Response::error(
            &req.id,
            "github_write_disabled",
            "GitHub comment writes are off. Nothing was posted or written locally. Ask the person to enable them and reconnect the session.",
        ));
    }
    Ok(())
}

pub(crate) fn parse_base_resource(
    req: &RawRequest,
    spelling: &str,
    operation: &str,
) -> Result<GithubResource, Response> {
    let resource = parse_resource(spelling).map_err(|error| {
        Response::error(&req.id, "invalid_resource", format!("{operation}: {error}"))
    })?;
    if resource.comment_selector.is_some() {
        return Err(Response::error(
            &req.id,
            "invalid_request",
            format!("{operation}: use a base issue:// or pr:// resource without /comments/..."),
        ));
    }
    Ok(resource)
}

pub(crate) fn working_directory(ctx: &AppContext) -> PathBuf {
    ctx.config()
        .project_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()))
}

pub(crate) fn run_governed_gh(
    ctx: &AppContext,
    req: &RawRequest,
    working_directory: &std::path::Path,
    args: &[String],
    body: &str,
) -> Result<std::process::Output, String> {
    let config = ctx.config();
    let worker = req.worker_session() || crate::sandbox_spawn::worker_jail_active();
    if worker && !crate::gh_shim::automatic::serves_workers(&config.github) {
        return Err(format!("{}: worker bot speech requires the governed gh shim; operator gh is not available here", crate::gh_shim::RefusalCode::WorkerNativeGh.as_str()));
    }
    let mut environment = unicode_environment(std::env::vars_os());
    // This `gh` run speaks for the requesting session. Its ticket is revoked
    // when this function returns, whether or not the shim used it.
    let _shim_launch = crate::gh_shim::automatic::launch(&config.github);
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue(
        req.session(),
        &req.id,
        &working_directory.display().to_string(),
    );
    crate::agent_child_env::inject(
        &config,
        &ctx.storage_dir(),
        &mut environment,
        ticket.value(),
    )
    .map_err(|error| format!("could not prepare the governed gh shim: {error}"))?;
    let _start_view = crate::gh_shim_speech::start_view::inject(
        ticket.value(),
        &mut environment,
        &ctx.storage_dir(),
    );
    if worker {
        environment.insert(
            crate::gh_shim_paths::GH_SHIM_WORKER_ENV.to_string(),
            "1".to_string(),
        );
    }

    let mut command = Command::new("gh");
    command
        .args(args)
        .current_dir(working_directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::agent_child_env::apply_to_command(&mut command, &environment);
    crate::privacy_spawn::install(&mut command, config.bash.disclaim_privacy, false)?;
    let child = command
        .spawn_locked()
        .map_err(|error| format!("could not start the governed gh shim: {error}"))?;
    if config.bash.disclaim_privacy {
        crate::privacy_spawn::note_session(req.session());
    }
    wait_for_governed_gh(child, body)
}

fn wait_for_governed_gh(
    mut child: std::process::Child,
    body: &str,
) -> Result<std::process::Output, String> {
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("could not open stdin for the governed gh shim".to_string());
    };
    std::thread::scope(|scope| {
        // Drain output while sending the body: either pipe can fill before the
        // child reads stdin. Always reap the child before considering write errors.
        let writer = scope.spawn(move || stdin.write_all(body.as_bytes()));
        let output = child.wait_with_output();
        let written = writer.join();
        let output =
            output.map_err(|error| format!("could not wait for the governed gh shim: {error}"))?;
        // A shim refusal is the primary failure even when it closed stdin early.
        // If the child claimed success, an incomplete body must still be an error.
        if output.status.success() {
            written
                .map_err(|_| {
                    "could not send the comment body to the governed gh shim: writer stopped"
                        .to_string()
                })?
                .map_err(|error| {
                    format!("could not send the comment body to the governed gh shim: {error}")
                })?;
        }
        Ok(output)
    })
}

fn unicode_environment(
    entries: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> HashMap<String, String> {
    // The environment passed to the child command uses Unicode strings. Ignore
    // entries that cannot be converted rather than panicking before spawning it.
    entries
        .into_iter()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

pub(crate) fn gh_failure_response(
    req: &RawRequest,
    output: std::process::Output,
    fallback: &str,
) -> Response {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let message = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if output.status.code() == Some(crate::gh_shim::REFUSAL_EXIT_STATUS) {
        return Response::error(
            &req.id,
            "gh_shim_refused",
            if message.is_empty() {
                fallback
            } else {
                message
            },
        );
    }
    Response::error(
        &req.id,
        "github_write_failed",
        if message.is_empty() {
            fallback.to_string()
        } else {
            crate::github_read::redact_gh_error(message)
        },
    )
}

pub(crate) fn reread_resource(
    req: &RawRequest,
    ctx: &AppContext,
    spelling: &str,
    working_directory: PathBuf,
) -> Result<crate::github_read::GithubReadCompletion, Response> {
    let gh_read = ctx.config().github.clone();
    let start = super::read::github_read_engine(ctx)
        .start_resource(
            &gh_read,
            spelling,
            working_directory,
            format!("session:{}", req.session()),
            None,
            GithubReadSelector::WholeDocument,
        )
        .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))?;
    super::read::wait_for_github_read(start)
        .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))
}

fn comment_create_args(resource: &GithubResource) -> Vec<String> {
    let mut args = vec![
        match resource.kind {
            GithubResourceKind::Issue => "issue",
            GithubResourceKind::PullRequest => "pr",
        }
        .to_string(),
        "comment".to_string(),
        resource.number.to_string(),
    ];
    if let Some(repository) = &resource.repository {
        args.extend(["-R".to_string(), repository.clone()]);
    }
    args.extend(["--body-file".to_string(), "-".to_string()]);
    args
}

fn command_url(stdout: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("https://") || line.starts_with("http://"))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, GithubConfig};
    use crate::context::default_language_provider_factory;
    use crate::harness::Harness;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn posted_comment_is_successful_without_an_ordinal_or_url() {
        let Some(root) = crate::upper_test_context::isolated_test_fixture(
            concat!(
                module_path!(),
                "::posted_comment_is_successful_without_an_ordinal_or_url"
            ),
            |root, command| {
                let mut search_path = vec![root.to_path_buf()];
                if let Some(path) = std::env::var_os("PATH") {
                    search_path.extend(std::env::split_paths(&path));
                }
                command.env("PATH", std::env::join_paths(search_path).unwrap());
            },
        ) else {
            return;
        };
        const URL: &str = "https://github.com/cortexkit/aft/issues/7#issuecomment-1";
        crate::executable_cache::write_executable(
            &root.join("gh"),
            format!("#!/bin/sh\nwhile IFS= read -r line; do :; done\ncase \"$1 $2 $3\" in\n'issue comment 7') printf '%s\\n' '{URL}' ;;\n'pr comment 8') exit 0 ;;\n*) exit 1 ;;\nesac\n").as_bytes(),
        )
        .unwrap();
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(root.clone()),
                storage_dir: Some(root.join("storage")),
                github: GithubConfig {
                    write: true,
                    read: false,
                    ..GithubConfig::default()
                },
                ..Config::default()
            },
        );
        let req: RawRequest = serde_json::from_value(json!({
            "id": "posted-comment", "command": "write", "params": {}
        }))
        .unwrap();

        for (resource, expected_url) in [
            ("issue://cortexkit/aft/7", Some(URL)),
            ("pr://cortexkit/aft/8", None),
        ] {
            let response = handle_comment_write(&req, &ctx, resource, "hello\n");
            assert!(response.success, "{:?}", response.data);
            assert_eq!(response.data["comment_url"].as_str(), expected_url);
            assert!(response.data.get("ordinal").is_none());
            let text = crate::subc_format::format_response("write", &response, false);
            let mut lines = text.lines();
            if let Some(url) = expected_url {
                assert_eq!(lines.next(), Some(url));
            }
            assert_eq!(
                lines.next(),
                Some("The comment is posted. AFT couldn't read the discussion again, so its number is missing here.")
            );
        }
    }

    #[test]
    fn comment_match_miss_bounds_a_large_needle() {
        let req: RawRequest = serde_json::from_value(json!({
            "id": "comment-miss", "command": "edit_match", "params": {}
        }))
        .unwrap();
        let needle = (0..400)
            .map(|index| format!("    let absent_{index} = {index};\n"))
            .collect::<String>();
        let response = apply_comment_match(
            &req,
            "issue://759/comments/2",
            "unrelated comment body\n",
            &needle,
            "replacement",
        )
        .unwrap_err();
        assert!(!response.success);
        assert_eq!(response.data["code"], "match_not_found");
        let message = response.data["message"].as_str().unwrap();
        assert!(message.starts_with(
            "edit_match: '    let absent_0 = 0;…' (400 lines, 10180 bytes) not found in issue://759/comments/2"
        ), "{message}");
        assert!(message.len() < 4096);
        assert!(!message.contains(&needle));
    }

    #[test]
    fn comment_match_miss_keeps_short_needle_text() {
        let req: RawRequest = serde_json::from_value(json!({
            "id": "comment-miss", "command": "edit_match", "params": {}
        }))
        .unwrap();
        let response = apply_comment_match(
            &req,
            "issue://759/comments/2",
            "",
            "ABSENT_TOKEN",
            "replacement",
        )
        .unwrap_err();
        assert_eq!(response.data["code"], "match_not_found");
        assert_eq!(
            response.data["message"].as_str(),
            Some(
                "edit_match: 'ABSENT_TOKEN' not found in issue://759/comments/2 (file has 0 lines)"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn worker_comment_cannot_use_operator_gh_when_the_shim_is_disabled() {
        let Some(root) = crate::upper_test_context::isolated_test_fixture(
            concat!(
                module_path!(),
                "::worker_comment_cannot_use_operator_gh_when_the_shim_is_disabled"
            ),
            |root, command| {
                let mut search_path = vec![root.to_path_buf()];
                if let Some(path) = std::env::var_os("PATH") {
                    search_path.extend(std::env::split_paths(&path));
                }
                command.env("PATH", std::env::join_paths(search_path).unwrap());
            },
        ) else {
            return;
        };
        let gh = root.join("gh");
        crate::executable_cache::write_executable(&gh,b"#!/bin/sh\nwhile IFS= read -r line; do :; done\nprintf invoked > \"$0.ran\"\nprintf 'https://github.com/cortexkit/aft/issues/7#issuecomment-1\\n'\n").unwrap();
        let mut config = Config::default();
        config.storage_dir = Some(root.join("storage"));
        config.github.shim = false;
        config.git.co_author = "off".into();
        let ctx = crate::test_context(default_language_provider_factory(), config);
        let mut request = RawRequest {
            id: "comment".into(),
            command: "write".into(),
            lsp_hints: None,
            session_id: Some("comment-session".into()),
            params: json!({}),
        };
        assert!(run_governed_gh(
            &ctx,
            &request,
            &root,
            &["issue".into(), "comment".into(), "7".into()],
            "hello"
        )
        .unwrap()
        .status
        .success());
        assert!(root.join("gh.ran").exists());
        std::fs::remove_file(root.join("gh.ran")).unwrap();
        request.params[crate::protocol::WORKER_SESSION_FIELD] = json!(true);
        let error = run_governed_gh(
            &ctx,
            &request,
            &root,
            &["issue".into(), "comment".into(), "7".into()],
            "hello",
        )
        .unwrap_err();
        assert!(error.contains("gh_shim_worker_native_gh"), "{error}");
        assert!(!root.join("gh.ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_early_shim_refusal_is_not_hidden_by_a_stdin_pipe_error() {
        let child = Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "exec 0<&-; printf 'fixture refusal' >&2; exit 86"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = wait_for_governed_gh(child, &"x".repeat(1024 * 1024)).unwrap();
        assert_eq!(output.status.code(), Some(86));
        assert_eq!(output.stderr, b"fixture refusal");
    }

    #[cfg(unix)]
    #[test]
    fn a_successful_child_still_reports_an_incomplete_stdin_write() {
        let child = Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "exec 0<&-; exit 0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let error = wait_for_governed_gh(child, &"x".repeat(1024 * 1024)).unwrap_err();
        assert!(error.contains("could not send the comment body"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_environment_entries_do_not_panic_comment_setup() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let invalid = OsString::from_vec(vec![0xff]);
        let environment = unicode_environment([
            (OsString::from("SAFE"), OsString::from("value")),
            (OsString::from("BAD_VALUE"), invalid.clone()),
            (invalid, OsString::from("bad key")),
        ]);
        assert_eq!(
            environment,
            HashMap::from([("SAFE".into(), "value".into())])
        );
    }

    #[test]
    fn pull_request_comment_args_use_the_same_body_file_contract() {
        let resource = parse_resource("pr://owner/repo/12").expect("parse pull request");
        assert_eq!(
            comment_create_args(&resource),
            [
                "pr",
                "comment",
                "12",
                "-R",
                "owner/repo",
                "--body-file",
                "-"
            ]
        );
    }

    #[test]
    fn untrusted_bind_refuses_before_parsing_or_spawning_gh() {
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                github: GithubConfig {
                    write: true,
                    ..GithubConfig::default()
                },
                ..Config::default()
            },
        );
        ctx.set_harness(Harness::Mcp {
            client: "github-write-test".to_string(),
        });
        let request = RawRequest {
            id: "untrusted-github-write".to_string(),
            command: "write".to_string(),
            lsp_hints: None,
            session_id: Some("test-session".to_string()),
            params: json!({
                "file": "issue://7",
                "content": "must not publish",
            }),
        };

        let response = ctx.with_force_restrict(&request.id, || {
            handle_comment_write(&request, &ctx, "issue://7", "must not publish")
        });
        assert!(!response.success);
        assert_eq!(response.data["code"], "github_write_disabled");
        assert_eq!(response.data["message"], "This session is not allowed to post GitHub comments. Nothing was posted or written locally. Ask the person to provide a session authorized to post if needed.");
    }
}
