use super::*;
use aft_net::secret_proxy::{Continuity, DispatchJournal, DispatchUse};

#[derive(Default)]
struct Notes(StdMutex<Vec<DispatchUse>>);

impl DispatchJournal for Notes {
    fn record(&self, dispatch: DispatchUse) -> std::io::Result<()> {
        let mut notes = self.0.lock().unwrap();
        if !notes
            .iter()
            .any(|old| old.same_credential_at_server(&dispatch))
        {
            notes.push(dispatch);
        }
        Ok(())
    }

    fn disable(&self) -> std::io::Result<()> {
        panic!("the approved operation did not identify its source")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_restart_fetch_uses_one_card_for_its_own_operation() {
    for before in [&[FETCH][..], &[PUSH, FETCH][..]] {
        let mut fixture = Fixture::new("git", true, false, true, 0, "once").await;
        let notes = Arc::new(Notes::default());
        fixture
            .proxy
            .set_continuity(Continuity::new(notes.clone(), Vec::new()))
            .unwrap();
        fixture.client.connect(true);
        for path in before {
            assert_eq!(fixture.request("GET", path)["status"], 200);
        }
        let shown = fixture.card_count();
        let (listener, setup) = fixture.proxy.export_setup().unwrap();
        fixture.proxy.stop();
        let scope = scope("git-proxy");
        let config = ProxyConfig::new(
            Arc::new(crate::secret::UnavailableVault),
            scope.clone(),
            scope,
            Vec::new(),
            None,
            Some(fixture.server.address.port()),
            "git-proxy".into(),
        );
        let local = LocalDelivery::new(Some(
            crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image(),
        ))
        .with_sources(Some(fixture.sources.clone()));
        let leader = aft_net::local_secret::caller::ProcessIdentity::from_peer_pid(
            fixture.client.process.id(),
        )
        .unwrap();
        let prior = notes.0.lock().unwrap().clone();
        let proxy = SecretProxy::restore_setup_for_test(
            config,
            Some(local),
            leader,
            listener,
            &setup,
            Continuity::new(notes, prior),
            fixture.server.client_tls.clone(),
        )
        .unwrap();
        proxy.test_upstream("localhost", fixture.server.address);
        fixture.client.connect(true);
        assert_eq!(fixture.request("GET", FETCH)["status"], 200);
        let cards = fixture.cards.requests.lock().unwrap();
        assert_eq!(cards.len() - shown, 1, "{:?}", &cards[shown..]);
        assert!(cards[shown].to_string().contains("Let Git download"));
    }
}
