use super::{AppContext, BashParams, RawRequest, Response};
use crate::local_secret::program_input_shape::{self, Shape};
use crate::local_secret::refusal::program_input::Reason;

pub(super) fn route(
    req: &RawRequest,
    ctx: &AppContext,
    params: &BashParams,
    remote: bool,
) -> Option<Response> {
    let response = |reason: Reason, label: &str| {
        let (code, text) = reason.render("", label);
        Response::error(&req.id, code, text)
    };
    match program_input_shape::classify(&params.command, cfg!(windows)) {
        Shape::Other => None,
        Shape::NearMiss(label) => Some(response(Reason::Shape, &label)),
        Shape::Windows => Some(response(Reason::Windows, "")),
        Shape::Program(input) => {
            if remote || params.pty {
                let why = if remote {
                    "a remote command"
                } else {
                    "an interactive terminal"
                };
                return Some(response(Reason::Unavailable(why), &input.label));
            }
            if params.sudo.is_some()
                || params.escape_sandbox.is_some()
                || params
                    .permissions_granted
                    .iter()
                    .any(|grant| grant.starts_with("esc_"))
            {
                return Some(response(Reason::Shape, &input.label));
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                Some(handle(req, ctx, params, input))
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = ctx;
                Some(response(Reason::Windows, &input.label))
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn handle(
    req: &RawRequest,
    ctx: &AppContext,
    params: &BashParams,
    input: program_input_shape::ProgramInput,
) -> Response {
    use crate::bash_background::program_input::{self as launch, Launch};
    use crate::local_secret::password_approval::{self, Plan};
    use crate::local_secret::program_input::{self, approval::Start};
    let (label, program) = (input.label.clone(), input.program.clone());
    let refuse = |reason| {
        let (code, text) = program_input::refusal(reason, &program, &label);
        Response::error(&req.id, code, text)
    };
    let Ok((scopes, _)) = crate::secret::call_context::current_call_scopes() else {
        return refuse(Reason::Unavailable("a call without a verified owner"));
    };
    let config = ctx.config();
    if params.background && !config.experimental_bash_background {
        return Response::error(&req.id, "feature_disabled", "Background commands are unavailable. Run in the foreground, or ask the person to enable background commands.");
    }
    if params.background && params.wait {
        return Response::error(
            &req.id,
            "invalid_request",
            "wait and background cannot be used together",
        );
    }
    if ctx.db().is_none() {
        return refuse(Reason::Other(
            crate::local_secret::refusal::Refusal::SecretApprovalUnavailable,
        ));
    }
    let workdir = super::resolve_workdir(params.workdir.as_deref(), ctx);
    if let Err(response) = check_permissions(req, ctx, params, &input, &workdir) {
        return response;
    }
    let project_trusted = !ctx.config_live().daemon_managed() && super::project_env_trusted(ctx);
    let path = params
        .env
        .get("PATH")
        .cloned()
        .or_else(|| {
            config
                .bash
                .configured_env(project_trusted)
                .into_iter()
                .find_map(|source| source.names.get("PATH").cloned())
        })
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_else(|| aft_base::effective_path::effective_path().to_os_string());
    let start = Start {
        input,
        project_root: config
            .project_root
            .clone()
            .unwrap_or_else(|| workdir.clone()),
        workdir,
        path,
        storage: ctx.storage_dir(),
        request_id: req.id.clone(),
        command: params.command.clone(),
        session: req.session().into(),
        purpose: params.description.clone(),
        authorization: scopes.authorization.stamp().clone(),
        lifetime: scopes.lifetime.stamp().clone(),
    };
    let Some(grant) = params
        .permissions_granted
        .iter()
        .find(|grant| password_approval::is_input_grant(grant))
    else {
        return match start.prepare() {
            Ok(plan) => Plan::Input(plan).approval_required(&req.id),
            Err(reason) => refuse(reason),
        };
    };
    let task_storage = crate::bash_background::task_storage_dir(ctx);
    let session_dir =
        crate::bash_background::persistence::session_tasks_dir(&task_storage, req.session());
    let handoff =
        match password_approval::take_input(grant, &start, ctx.bash_background(), &session_dir) {
            Ok(handoff) => handoff,
            Err(reason) => return refuse(reason),
        };
    let workdir = program_input::workdir(&handoff);
    let (response, failure) = program_input::with_handoff(handoff, || {
        launch::spawn(
            ctx,
            Launch {
                request_id: &req.id,
                session: req.session(),
                command: &params.command,
                workdir,
                hard_kill: super::hard_kill_for(params),
                background: params.background,
                notify: params.notify_on_completion,
                compressed: params.compressed,
            },
        )
    });
    if let Some(reason) = failure {
        return refuse(reason);
    }
    if response.data["code"] == "program_input_unverified" {
        return refuse(Reason::Unverified);
    }
    response
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_permissions(
    req: &RawRequest,
    ctx: &AppContext,
    params: &BashParams,
    input: &program_input_shape::ProgramInput,
    workdir: &std::path::Path,
) -> Result<(), Response> {
    use crate::bash_permissions::{self, PermissionKind};
    let command = params.command[..input.words_end].trim();
    let (mut asks, part) = bash_permissions::scan_report::unreadable_part_of(|| {
        super::scanner_permission_asks(
            params,
            ctx,
            command,
            workdir,
            req.session(),
            true,
            None,
            true,
            false,
            bash_permissions::scan::ScanShell::ThisComputer,
        )
    });
    let principal = crate::sandbox_spawn::current_authenticated_principal();
    ctx.filter_bash_outside_asks(
        &req.id,
        &mut asks,
        !crate::sandbox_spawn::principal_requires_strict(&principal),
    )?;
    if !ctx.config().bash_permissions && !params.permissions_requested {
        // The extra scan checks file access rules. It doesn't enable the
        // separate Bash command-pattern permission preference.
        asks.retain(|ask| ask.kind != PermissionKind::Bash);
    }
    if super::permissions_granted_cover(&asks, &params.permissions_granted) {
        return Ok(());
    }
    let part = part.filter(|_| asks.iter().any(|ask| ask.unreadable));
    let mut response = bash_permissions::permission_required(&req.id, &params.command, asks);
    bash_permissions::name_unreadable_part(&mut response, command, part.as_deref());
    Err(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_input_refuses_input_intent_before_admitting_shell_execution() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        let req = RawRequest {
            id: "route-program-input".into(),
            command: "bash".into(),
            session_id: Some("route-program-input".into()),
            lsp_hints: None,
            params: serde_json::Value::Null,
        };
        let parse = |command: &str, pty: bool| {
            serde_json::from_value(serde_json::json!({"command":command, "pty":pty})).unwrap()
        };
        let near = route(
            &req,
            &ctx,
            &parse("echo '{{ck-secret:x}}' | tool", false),
            false,
        )
        .unwrap();
        assert_eq!(near.data["code"], "program_input_shape");
        assert!(route(
            &req,
            &ctx,
            &parse(
                "curl -H @- <<< 'Authorization: Bearer {{ck-secret:x}}'",
                false
            ),
            false
        )
        .is_none());
        for (remote, pty) in [(true, false), (false, true), (false, false)] {
            let reply = route(
                &req,
                &ctx,
                &parse("tool <<< '{{ck-secret:x}}'", pty),
                remote,
            )
            .unwrap();
            assert_eq!(
                reply.data["code"],
                if cfg!(windows) {
                    "program_input_unsupported_os"
                } else {
                    "program_input_unavailable"
                }
            );
        }
    }
}
