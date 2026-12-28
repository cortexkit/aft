use super::*;

struct CountedVault {
    vault: Arc<StrictVault>,
    calls: AtomicUsize,
    extra_release_at: Option<usize>,
}

impl SecretUseTransport for CountedVault {
    fn secret_local_use(
        &self,
        request: &Request,
    ) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.extra_release_at == Some(call) {
            self.vault.reply_once(json!({"result": {
                "status": "released", "kind": "local_program", "use": "sudo_password",
                "value": "unexpected-fake-password"
            }}));
        }
        self.vault.secret_local_use(request)
    }

    fn secret_use(&self, params: Value) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        self.vault.secret_use(params)
    }
}

impl CountedVault {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn saved(extra_release_at: Option<usize>) -> (Fixture, Arc<CountedVault>) {
    let mut f = fixture();
    deposit_sudo(&f);
    let vault = Arc::new(CountedVault {
        vault: f.vault.clone(),
        calls: AtomicUsize::new(0),
        extra_release_at,
    });
    f.broker.vault = vault.clone();
    (f, vault)
}

fn wire(f: &Fixture) -> Request {
    let request = sudo();
    Request::sudo_password(
        &f.broker.context.stamp,
        f.broker.command(),
        SudoTarget {
            user: request.target_user,
        },
        SudoDetails {
            purpose: &f.broker.context.purpose,
            expects: &request.expects,
            undoable: request.undoable,
        },
    )
    .unwrap()
}

#[tokio::test]
async fn sudo_without_a_prompt_leaves_the_password_unfetched_and_retry_requires_a_new_card() {
    let (f, vault) = saved(None);
    let mut first = f.broker.sudo(sudo()).await.unwrap();
    first.spawn_sudo(|| ()).await.unwrap();
    let (value, deferred) = first.test_state();
    assert!(value.is_none() && deferred);
    drop(first);
    assert_eq!(
        vault.calls(),
        1,
        "ending the command must not fetch the password"
    );

    let mut second = f.broker.sudo(sudo()).await.unwrap();
    let (value, deferred) = second.test_state();
    assert!(
        value.is_none() && deferred,
        "the leftover release is not in the new approval"
    );
    assert_eq!(f.cards.requests.lock().unwrap().len(), 2);
    assert_eq!(
        vault.calls(),
        3,
        "retry consumes the old grant and asks for a card"
    );
    second.spawn_sudo(|| ()).await.unwrap();
    second
        .deliver(|value| assert_eq!(value.expose(), b"fake-password"))
        .await
        .unwrap();
    assert_eq!(vault.calls(), 4);
}

#[tokio::test]
async fn sudo_dropped_without_starting_also_requires_a_new_card() {
    let (f, vault) = saved(None);
    drop(f.broker.sudo(sudo()).await.unwrap());
    let second = f.broker.sudo(sudo()).await.unwrap();
    assert!(second.test_state().1);
    assert_eq!(f.cards.requests.lock().unwrap().len(), 2);
    assert_eq!(vault.calls(), 3);
}

#[tokio::test]
async fn sudo_refuses_if_the_one_repeat_returns_another_release() {
    let (f, vault) = saved(Some(3));
    drop(f.broker.sudo(sudo()).await.unwrap());

    assert_eq!(
        f.broker.sudo(sudo()).await.err(),
        Some(nothing(Program::Sudo, NothingGiven::VaultRefused))
    );
    assert_eq!(vault.calls(), 3);
    assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sudo_prompt_makes_only_one_password_request_and_clears_the_mark() {
    let (f, vault) = saved(None);
    let mut first = f.broker.sudo(sudo()).await.unwrap();
    first.spawn_sudo(|| ()).await.unwrap();
    assert_eq!(vault.calls(), 1);
    first
        .deliver(|value| assert_eq!(value.expose(), b"fake-password"))
        .await
        .unwrap();
    assert_eq!(vault.calls(), 2);
    assert!(!f.broker.sudo_grants.acquire(&wire(&f)).await.is_marked());
}

#[tokio::test]
async fn sudo_refused_at_start_releases_the_slot_but_keeps_the_mark() {
    let (f, vault) = saved(None);
    let mut first = f.broker.sudo(sudo()).await.unwrap();
    f.lost.send_replace(true);
    assert_eq!(
        first
            .spawn_sudo(|| panic!("start must be refused"))
            .await
            .err(),
        Some(nothing(Program::Sudo, NothingGiven::RouteLost))
    );
    f.lost.send_replace(false);

    let second = f.broker.sudo(sudo()).await.unwrap();
    assert!(second.test_state().1);
    assert_eq!(f.cards.requests.lock().unwrap().len(), 2);
    assert_eq!(vault.calls(), 3);
}

#[tokio::test]
async fn simultaneous_identical_sudo_commands_each_need_a_card() {
    let (f, vault) = saved(None);
    let mut first = f.broker.sudo(sudo()).await.unwrap();
    first.spawn_sudo(|| ()).await.unwrap();
    let mut second = Box::pin(f.broker.sudo(sudo()));
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut second)
        .await
        .is_err());
    assert_eq!(
        vault.calls(),
        1,
        "the second command must wait before querying the vault"
    );
    first
        .deliver(|value| assert_eq!(value.expose(), b"fake-password"))
        .await
        .unwrap();

    let mut second = second.await.unwrap();
    assert!(second.test_state().1);
    assert_eq!(f.cards.requests.lock().unwrap().len(), 2);
    second.spawn_sudo(|| ()).await.unwrap();
    second
        .deliver(|value| assert_eq!(value.expose(), b"fake-password"))
        .await
        .unwrap();
    assert_eq!(vault.calls(), 4);
}

#[tokio::test]
async fn sudo_accepts_an_unmarked_release_after_a_yes_to_a_card_the_vault_filed() {
    let (f, vault) = saved(None);
    f.vault.files_cards(true);
    f.vault.secret_local_use(&wire(&f)).unwrap();
    let open = f.vault.open_requests();
    assert_eq!(open.len(), 1);
    f.vault.approve(&open[0], VaultDuration::Once).unwrap();

    let mut first = f.broker.sudo(sudo()).await.unwrap();
    assert!(!first.test_state().1);
    first.spawn_sudo(|| ()).await.unwrap();
    first
        .deliver(|value| assert_eq!(value.expose(), b"fake-password"))
        .await
        .unwrap();
    assert_eq!(vault.calls(), 1);
    assert!(f.cards.requests.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn sudo_unused_grant_mark_expires() {
    let (f, _) = saved(None);
    drop(f.broker.sudo(sudo()).await.unwrap());
    let lease = f.broker.sudo_grants.acquire(&wire(&f)).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    assert!(
        lease.is_marked(),
        "retain the mark through the vault's full grant lifetime"
    );
    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(!lease.is_marked());
}
