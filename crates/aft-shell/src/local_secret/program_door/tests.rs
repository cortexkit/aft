use super::*;
use crate::secret::{call_context::SecretScopeGuard, Ineligibility, SecretScope};
use std::ffi::{OsStr, OsString};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;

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
fn outside_environment_only_picks_up_permitted_command_changes() {
    let initial: Environment = [
        ("PATH".into(), "/project/shims:/project/bin".into()),
        ("AWS_ACCESS_KEY_ID".into(), "secret".into()),
        ("AWS_PROFILE".into(), "call".into()),
        ("AWS_CONFIG_FILE".into(), "/closed/aws".into()),
        ("HTTPS_PROXY".into(), "call-proxy".into()),
    ]
    .into();
    let current: Environment = [
        ("PATH".into(), "/script".into()),
        ("LD_PRELOAD".into(), "/script/hook".into()),
        ("AWS_CONFIG_FILE".into(), "/closed/aws".into()),
        ("HTTPS_PROXY".into(), "call-proxy".into()),
        ("LC_TIME".into(), "".into()),
        ("AFT_MANAGED_GIT_PROXY".into(), "0".into()),
        ("GIT_CONFIG_COUNT".into(), "1".into()),
        ("GIT_CONFIG_KEY_0".into(), "http.proxy".into()),
    ]
    .into();
    let sources = EnvironmentSources {
        base: [(
            "PATH".into(),
            "/task/io/startup-image/shims:/daemon/run/aft-pinned-1-2/shims:/usr/bin".into(),
        )]
        .into(),
        user: [
            ("HTTPS_PROXY".into(), Some("user-proxy".into())),
            ("AWS_ACCESS_KEY_ID".into(), Some("user-secret".into())),
            ("AWS_REGION".into(), Some("user-region".into())),
        ]
        .into(),
        call: [
            ("PATH".into(), Some("/project/bin".into())),
            ("AWS_PROFILE".into(), Some("call".into())),
            ("AWS_CONFIG_FILE".into(), Some("/closed/aws".into())),
            ("HTTPS_PROXY".into(), Some("call-proxy".into())),
        ]
        .into(),
    };
    let mut request = Request::new(
        "aws".into(),
        vec!["s3".into()],
        "/project".into(),
        &initial,
        &current,
    );
    let environment = request.refilter(&initial);
    let fd = || std::fs::File::open(".").unwrap().into();
    let start = Start {
        request,
        environment,
        descriptors: Descriptors {
            stdin: fd(),
            stdout: fd(),
            stderr: fd(),
            working_directory: fd(),
        },
        target: None,
        gh_owners: None,
    };
    let outside = sources.outside(&start, true);
    assert_eq!(
        outside.values,
        [
            ("AWS_CONFIG_FILE".into(), "/closed/aws".into()),
            ("AWS_REGION".into(), "user-region".into()),
            ("HTTPS_PROXY".into(), "user-proxy".into()),
            ("LC_TIME".into(), "".into()),
            (
                "PATH".into(),
                "/daemon/run/aft-pinned-1-2/shims:/usr/bin".into()
            ),
        ]
        .into()
    );
    assert_eq!(
        outside.assignments().collect::<Vec<_>>(),
        [
            ("AWS_CONFIG_FILE", OsStr::new("/closed/aws")),
            ("AWS_REGION", OsStr::new("user-region"))
        ]
    );
    let quota = OmittedNames::default();
    assert_eq!(
        quota.notices("aws", outside.omitted()),
        [
            "`LD_PRELOAD` wasn't passed to `aws`, because it runs outside the sandbox.",
            "`PATH` wasn't passed to `aws`, because it runs outside the sandbox.",
            "`HTTPS_PROXY` wasn't passed to `aws`, because it runs outside the sandbox.",
        ]
    );
    assert!(quota.notices("aws", &["NEW".into()]).is_empty());
    assert!(!sources
        .outside(&start, false)
        .values
        .contains_key(OsStr::new("AWS_CONFIG_FILE")));
}

#[test]
fn directory_check_refuses_another_directory_at_the_same_path() {
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("project");
    std::fs::create_dir(&path).unwrap();
    let initial = std::fs::File::open(&path).unwrap();
    assert!(check_directory("vercel", &path, initial.as_fd()).is_ok());
    std::fs::rename(&path, parent.path().join("moved")).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(check_directory("vercel", &path, initial.as_fd()).unwrap_err(), Stop::Line {
        line: "`vercel` can't run outside the sandbox from this folder, because the folder exists only inside. Change to a folder of the project.".into()
    });
}

#[test]
fn executable_pin_accepts_identical_content_but_keeps_the_found_name() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let parent = tempfile::tempdir().unwrap();
    let first = parent.path().join("launcher-first");
    let second = parent.path().join("launcher-second");
    let name = parent.path().join("vercel");
    for path in [&first, &second] {
        std::fs::write(path, "#!/bin/sh\nexit 42\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    symlink(&first, &name).unwrap();
    let pin = ProgramIdentity::inspect(&name).unwrap();
    assert_eq!(&pin.found_path, name.as_os_str());
    assert_eq!(
        pin.resolved_path,
        first.canonicalize().unwrap().into_os_string()
    );
    std::fs::remove_file(&name).unwrap();
    symlink(&second, &name).unwrap();
    assert!(pin.matches_current());
    std::fs::write(&second, "#!/bin/sh\nexit 43\n").unwrap();
    assert!(!pin.matches_current());
    assert!(ProgramIdentity::inspect(&std::env::current_exe().unwrap()).is_err());
}

#[test]
fn only_a_system_program_may_be_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let sudo = Path::new("/usr/bin/sudo");
    if sudo.exists() {
        let pin = ProgramIdentity::inspect(sudo).unwrap();
        assert!(pin.matches_current());
        // On macOS only root can read it, so there is no checksum to compare.
        #[cfg(target_os = "macos")]
        assert_eq!(pin.sha256, None);
    }
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let own = folder.path().join("vercel");
    std::fs::write(&own, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o111)).unwrap();
    assert_eq!(
        ProgramIdentity::inspect(&own).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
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
