use super::policy_fixture::SandboxFixture;
use super::*;

#[test]
fn sandbox_escape_grant_outlives_the_ordinary_host_prompt_window() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("project");
    let storage = fixture.path().join("storage");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.clone());
    config.storage_dir = Some(storage.clone());
    let ctx = SandboxFixture::new(config);
    let principal = AuthenticatedPrincipal::FirstParty;
    let environment = approved_payload_environment(&HashMap::new(), &fixture.path().join("tmp"));
    let id = mint_host_escalation_grant(
        &ctx,
        &principal,
        b"pwd",
        &root,
        &root,
        Path::new("/bin/sh"),
        &environment,
        &storage,
        "escape-ttl",
    )
    .unwrap();
    super::sandbox_escape::retain_host_escalation_for_escape(&ctx, &id).unwrap();
    let store = ctx.escalation_grants().inner_lock();
    let expires = store.grants[&id].expires_at;
    assert!(expires > Instant::now() + ESCALATION_GRANT_TTL);
    assert!(
        expires >= Instant::now() + Duration::from_millis(super::sandbox_escape::EXPIRES_IN_MS)
    );
}

#[test]
fn sandbox_escape_worker_grant_is_unusable_until_approved_and_cannot_replay() {
    check_worker_escape_grant(false);
}

#[test]
fn sandbox_escape_worker_minted_grant_requires_approval_for_unjailed_spenders() {
    check_worker_escape_grant(true);
}

fn check_worker_escape_grant(mint_as_worker: bool) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let ctx = SandboxFixture::new(crate::config::Config::default());
    let principal = AuthenticatedPrincipal::FirstParty;
    let environment = approved_payload_environment(&HashMap::new(), &root.join("tmp"));
    let id = with_worker_jail(mint_as_worker, || {
        mint_host_escalation_grant(
            &ctx,
            &principal,
            b"pwd",
            root,
            root,
            Path::new("/bin/sh"),
            &environment,
            root,
            "worker-escape",
        )
    })
    .unwrap();
    sandbox_escape::retain_host_escalation_for_escape(&ctx, &id).unwrap();
    let attempt = HostEscalationAttempt {
        grant_id: id.clone(),
        command: b"pwd".to_vec(),
        root: root.into(),
        cwd: root.into(),
        shell_path: Path::new("/bin/sh").into(),
        environment,
    };
    let consume = || consume_host_escalation_grant_at(&ctx, &principal, &attempt, Instant::now());
    if mint_as_worker {
        assert!(matches!(consume(), Err(EscalationRefusal::WrongPrincipal)));
    }
    with_worker_jail(true, || {
        assert!(matches!(consume(), Err(EscalationRefusal::WrongPrincipal)));
        sandbox_escape::approve_worker_grant(&ctx, &id);
        assert!(consume().is_ok());
        assert!(matches!(consume(), Err(EscalationRefusal::Consumed)));
    });
}
