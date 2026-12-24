//! Whole tool calls of a main agent without a stored mode: which of them put a
//! card in front of the person under each `file_access.outside_project`.
use super::*;
use aft_base::config::OutsideProject;

fn unstored_head() -> Fixture {
    let f = fixture(FakeCingulate::up());
    let removed = f
        .ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .execute("DELETE FROM access_modes", [])
        .unwrap();
    assert_eq!(removed, 1, "the fixture stores a mode for its head");
    f
}

fn set_outside(f: &Fixture, setting: OutsideProject) {
    f.ctx
        .update_config(|config| config.file_access.outside_project = setting);
}

#[tokio::test]
async fn open_head_session_gets_the_card_as_soon_as_the_setting_is_ask() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let target = f.dir.path().join("elsewhere.txt");
    set_outside(&f, OutsideProject::Allow);
    let allowed = f.read(&f.head, &target, 1).await;
    assert!(text(&allowed).contains("unheld contents"), "{allowed}");
    assert!(f.fake.calls("consent.request").is_empty());

    set_outside(&f, OutsideProject::Ask);
    let pending = f.read(&f.head, &target, 2).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let requests = f.fake.calls("consent.request");
    assert_eq!(requests.len(), 1);
    f.fake.answer(
        requests[0]["call_key"].as_str().unwrap(),
        json!({"state":"settled","outcome":"allow_once","answered_by":"user"}),
    );
    let reply = f.settled_read(&f.head, &target, 3).await;
    assert!(text(&reply).contains("unheld contents"), "{reply}");

    set_outside(&f, OutsideProject::Refuse);
    let refused = f.read(&f.head, &target, 4).await;
    assert_eq!(code(&refused), "path_outside_root", "{refused}");
    assert_eq!(f.fake.calls("consent.request").len(), 1);
}

/// Nobody can answer for these calls. They must end at once with the refusal
/// they have today, without a card and without waiting for its time limit.
#[tokio::test]
async fn head_calls_without_anybody_to_answer_refuse_without_a_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = unstored_head();
    set_hold_budget_for_test(Some(Duration::from_secs(600)));
    set_outside(&f, OutsideProject::Ask);
    let target = f.dir.path().join("elsewhere.txt");
    let route = |change: &dyn Fn(&mut RouteIdentityData)| {
        let mut route = identity(&f.head_root, Some(stamp("head", "head", None)));
        change(Arc::get_mut(&mut route.0).unwrap());
        route
    };
    let carrier = |data: &mut RouteIdentityData, name: &str| {
        let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal
        else {
            panic!("the fixture binds a route")
        };
        *principal_id = Some(name.into());
    };
    let flow = route(&|data| {
        data.scope.as_mut().unwrap().attributes.flow_id = Some("flow".into());
        carrier(data, "reserved:plexus");
    });
    let unknown_carrier = route(&|data| carrier(data, "reserved:plexus"));
    let rich_ui = route(&|data| carrier(data, "reserved:occipital"));
    let no_scope = route(&|data| data.scope = None);
    let started = Instant::now();
    for (index, route) in [flow, unknown_carrier, rich_ui, no_scope]
        .iter()
        .enumerate()
    {
        let reply = f.read(route, &target, 10 + index as u64).await;
        assert_eq!(code(&reply), "path_outside_root", "{index}: {reply}");
        assert!(!reply.to_string().contains("unheld contents"), "{reply}");
    }
    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn head_bash_folder_question_follows_the_setting() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = unstored_head();
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = crate::config::SandboxMode::Off;
        config.bash_permissions = true;
    });
    let input = f.dir.path().join("elsewhere.txt");
    let command = json!({"command": format!("cd . < '{}'", input.display())});
    for (corr, setting, refusal) in [
        (1, OutsideProject::Allow, None),
        (2, OutsideProject::Ask, Some("permission_required")),
        (3, OutsideProject::Refuse, Some("path_outside_root")),
    ] {
        set_outside(&f, setting);
        let reply = f
            .checkout_tool(&f.head, "bash", command.clone(), corr, |req, ctx| {
                crate::commands::bash::handle(&req, ctx)
            })
            .await;
        match refusal {
            None => assert_ne!(reply["isError"], true, "{reply}"),
            Some(refusal) => {
                assert_eq!(reply["isError"], true, "{setting:?}: {reply}");
                assert!(
                    code(&reply) == refusal || text(&reply).contains("cannot approve"),
                    "{setting:?}: {reply}"
                );
            }
        }
    }
}
