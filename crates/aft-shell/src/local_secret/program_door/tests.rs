use super::*;
use crate::secret::{call_context::SecretScopeGuard, Ineligibility, SecretScope};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;

#[test]
fn eligibility_is_local_head_only_and_open_serves_only_sudo() {
    let make = |remote, pty, placeholder| {
        EligibleDoor::for_call(SandboxMode::Off, remote, pty, placeholder)
    };
    assert!(make(false, false, false).is_none());
    for rejected in [
        Ineligibility::Standalone,
        Ineligibility::PluginOnlyRoute,
        Ineligibility::OtherOwner,
        Ineligibility::WorkerRunSession,
    ] {
        let _scope = SecretScopeGuard::install(Some(Err(rejected)));
        assert!(make(false, false, false).is_none());
    }
    for (form, kind, expected) in [
        (EligibilityForm::DirectHead, "head", true),
        (EligibilityForm::BoundCodemode, "head", true),
        (EligibilityForm::DirectWorker, "worker", false),
    ] {
        let stamp = serde_json::from_value(serde_json::json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": "program-door-test", "scope_epoch": 1, "kind": kind,
            "owner_authorized": true
        }))
        .unwrap();
        let scope = SecretScope::from_stamp(&stamp);
        let _scope = SecretScopeGuard::install(Some(Ok((
            CallScopes {
                authorization: scope.clone(),
                lifetime: scope,
            },
            form,
        ))));
        assert!(make(true, false, false).is_none());
        assert!(make(false, true, false).is_none());
        assert!(make(false, false, true).is_none());
        let open = make(false, false, false);
        assert_eq!(open.is_some(), expected);
        if let Some(open) = open {
            assert!(open.serves("sudo"));
            assert!(!open.serves("docker"));
            let sandboxed =
                EligibleDoor::for_call(SandboxMode::Standard, false, false, false).unwrap();
            assert!(sandboxed.serves("sudo"));
            assert!(sandboxed.serves("docker"));
        }
    }
}

fn request(arg: OsString, folder: OsString) -> Request {
    Request::new(
        "vercel".into(),
        vec![arg],
        folder,
        &Environment::new(),
        &Environment::new(),
    )
}

#[test]
fn shown_form_keeps_original_arguments_and_refuses_unreadable_bytes() {
    let argument = "one\ntwo\t'\\three";
    let readable = request(argument.into(), "/project".into());
    assert_eq!(
        shown_call(&readable, []),
        Ok("vercel $'one\\ntwo\\t\\'\\\\three'".into())
    );
    assert_eq!(readable.arguments().next(), Some(OsStr::new(argument)));
    let invalid = OsString::from_vec(vec![b'/', 0xFF]);
    for bad in [
        request(invalid.clone(), "/project".into()),
        request("ok".into(), invalid),
        request("disguise\u{202e}".into(), "/project".into()),
    ] {
        assert_eq!(shown_call(&bad, []), Err(ShowError::Unreadable));
        assert_eq!(ShowError::Unreadable.reason(&bad), Stop::Line {
            line: "`vercel` didn't start: its arguments hold characters that can't be shown to the person.".into()
        });
    }
}

#[test]
fn the_limit_counts_shown_chars_and_redacted_assignments() {
    // `vercel ` and the Unicode argument's two quotes use nine characters.
    for (length, fits) in [(1991, true), (1992, false)] {
        let call = request("é".repeat(length).into(), "/project".into());
        let shown = shown_call(&call, []);
        assert_eq!(shown.is_ok(), fits);
        if fits {
            assert_eq!(shown.unwrap().chars().count(), 2000);
        } else {
            assert_eq!(shown, Err(ShowError::TooLong));
        }
    }
    let call = request("deploy".into(), "/project".into());
    let shown = shown_call(
        &call,
        [
            ("TERM", OsStr::new("")),
            (
                "KUBECONFIG",
                OsStr::new("https://user:password@example.org"),
            ),
        ],
    )
    .unwrap();
    assert_eq!(shown, "TERM= KUBECONFIG=(hidden) vercel deploy");
    assert_eq!(too_long_line(&call), "`vercel` didn't start: the call is too long to show to the person. Use a shorter one, for example with a file.");
}
