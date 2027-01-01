use super::super::publication_fixture::PublicationFixture;
use super::*;
use crate::synapse_embed::pause_test_support::with_fake_synapse_catalog;
use aft_base::project_content::Probe;
use aft_documents::{DocumentReader, Locator, PartKind, TextBuilder};
use aft_store::ContentKey;
use serde_json::json;
use std::sync::atomic::AtomicU64;

fn settled(work: &Work, ready: usize) -> bool {
    let state = work.document_vectors.state.lock();
    !work.document_vectors.running.load(Ordering::Acquire)
        && state.retry.is_some()
        && state.progress.ready == ready
        && state.progress.cause.is_none()
}

fn digest(work: &Work, relative: &str) -> Option<Digest128> {
    work.document_vectors
        .state
        .lock()
        .ready_files
        .get(Path::new(relative))
        .map(|file| file.digest)
}

fn wait_for(work: &Work, step: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "{step}: {:?}",
            work.document_vectors.state.lock().progress
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn document_fill_timer_does_not_read_finished_files_or_membership() {
    let models = json!({"table_epoch": 1, "models":[{
        "model_id":"fixture-document-model", "task":"embed", "suited_for":["text"],
        "fingerprint":"fixture-text", "recommended_batch":{"rows":8,"token_budget":3072},
    }]});
    with_fake_synapse_catalog(
        models,
        Arc::new(AtomicU64::new(0)),
        0,
        |_| unreachable!(),
        |config, requests| {
            let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
            let checkout = fixture.checkout_handle();
            let work = &checkout.work;
            let root = fixture.root();
            let cache = fixture.storage();
            let note = root.join("changed.md");
            let other = root.join("stable.md");
            let document = root.join("saved.pdf");
            std::fs::write(&note, "A note before the edit.").unwrap();
            std::fs::write(&other, "Another note left alone.").unwrap();
            let contents = b"%PDF-1.7\nSynthetic fixture with saved text.\n";
            std::fs::write(&document, contents).unwrap();
            let mut text = TextBuilder::new(1_024);
            text.begin(
                PartKind::Page,
                "page 1",
                None,
                1,
                Locator::Page { number: 1 },
            );
            text.line("The notice is unchanged.");
            DocumentReader::global().keep_for_test(
                cache,
                ContentKey::of(contents),
                text.finish(Format::Pdf, None),
            );
            fixture.note_paths(&[note.clone(), other.clone(), document.clone()]);
            work.document_vectors.state.lock().settings = Some(Arc::new(Settings {
                cache: cache.to_path_buf(),
                semantic: config,
                search: SearchConfig::default(),
                checkout_retention: Duration::from_secs(3600),
                read_deny: Vec::new(),
                scans: false,
            }));
            checkout.configure_document_text(super::super::documents::Settings {
                cache: cache.to_path_buf(),
                model_storage: cache.to_path_buf(),
                read_deny: Vec::new(),
                scans: false,
            });
            wait_for(work, "initial fill", || settled(work, 3));
            assert!(digest(work, "saved.pdf").is_some());
            let old = digest(work, "changed.md").unwrap();

            let source = Probe::new(root);
            let store = Probe::new(cache);
            let before = requests.lock().unwrap().len();
            for _ in 0..3 {
                let mut state = work.document_vectors.state.lock();
                state.retry.take();
                state.probed_at = Some(Instant::now() - RECHECK);
                drop(state);
                work.document_model_timer_turn();
                wait_for(work, "timer turn", || settled(work, 3));
            }
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len() - before, 3);
            assert!(requests[before..]
                .iter()
                .all(|(_, call)| call["method"] == "models.list"));
            drop(requests);
            assert_eq!(source.paths(), Vec::<PathBuf>::new());
            assert_eq!(store.paths(), Vec::<PathBuf>::new());

            std::fs::write(&note, "The new text was written to this note only.").unwrap();
            fixture.note_paths(&[note.clone()]);
            wait_for(work, "changed note", || {
                settled(work, 3) && digest(work, "changed.md").is_some_and(|new| new != old)
            });
            assert_eq!(source.paths(), [note.clone()]);
            assert!(
                !store.paths().is_empty(),
                "the membership probe did not see a real survey"
            );

            let new_note = root.join("new.md");
            std::fs::write(&new_note, "A new note is surfaced by the listing.").unwrap();
            fixture.note_paths(&[new_note.clone()]);
            wait_for(work, "new note", || settled(work, 4));
            assert_eq!(source.paths(), [note, new_note]);
        },
    );
}

#[test]
fn document_fill_retry_backs_off_until_the_cause_clears() {
    let mut state = State::default();
    state.progress.cause = Some(ON_BATTERY);
    for secs in [30, 60, 120, 240, 480, 600, 600] {
        assert_eq!(state.retry_after(), Duration::from_secs(secs));
    }
    state.progress.cause = None;
    assert_eq!(state.retry_after(), RECHECK);
    state.progress.cause = Some(ON_BATTERY);
    assert_eq!(state.retry_after(), RECHECK);
}

#[test]
fn on_battery_document_urgency_is_bounded_per_rolling_hour() {
    let root = Path::new("checkout");
    let folder = root.join("inbox");
    let files: Vec<_> = (0..500).map(|i| folder.join(format!("{i}.pdf"))).collect();
    let mut edits = DocumentEdits::default();
    let now = Instant::now();
    edits.pending.insert(b"inbox".to_vec());
    let first = edits.urgent(files.iter().map(PathBuf::as_path), root, now);
    assert_eq!(first, files[..20].iter().cloned().collect());
    edits.pending.insert(b"inbox/0.pdf".to_vec());
    edits.pending.insert(b"inbox/25.pdf".to_vec());
    let later = edits.urgent(
        files.iter().map(PathBuf::as_path),
        root,
        now + URGENT_WINDOW / 2,
    );
    assert_eq!(later, first, "another edit cannot exceed the hourly limit");
    let expired = edits.urgent(
        files.iter().map(PathBuf::as_path),
        root,
        now + URGENT_WINDOW,
    );
    assert_eq!(
        expired,
        HashSet::from([files[0].clone()]),
        "only the re-edited file is still urgent"
    );
    edits.pending.insert(b"inbox/25.pdf".to_vec());
    assert_eq!(
        edits.urgent(
            files.iter().map(PathBuf::as_path),
            root,
            now + URGENT_WINDOW
        ),
        HashSet::from([files[0].clone(), files[25].clone()])
    );
}

#[test]
fn on_battery_document_fill_parks_idle_work_but_saves_a_recent_edit() {
    use crate::synapse_embed::route_fixture::{Computer, Daemon, Reply};
    use std::sync::Mutex;

    let daemon = Daemon::with_computer(Arc::new(Mutex::new(Computer {
        module_version: "0.1.0-alpha.13",
        models: json!({"table_epoch":1, "on_battery":true, "models":[{
            "model_id":"fixture-document-model", "task":"embed", "suited_for":["text"],
            "fingerprint":"pinned", "dims":2, "device_class":"cpu",
            "recommended_batch":{"rows":8,"token_budget":3072}
        }]}),
        replies: Some(Arc::new(|request| {
            (request["method"] == "embed.batch" && request["params"]["can_wait"] == true).then(
                || {
                    Reply::Error(json!({"code":"on_battery", "message":"CPU on battery",
                    "detail":{"class":"transient", "details":{"retry_after_ms":900_000}}}))
                },
            )
        })),
        ..Computer::with_model()
    })));
    let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
    let checkout = fixture.checkout_handle();
    let work = &checkout.work;
    let cache = fixture.storage().to_path_buf();
    let older = fixture.root().join("older.md");
    std::fs::write(&older, "An untouched document with no vectors yet.").unwrap();
    fixture.note_paths(&[older]);
    work.document_vectors.state.lock().settings = Some(Arc::new(Settings {
        cache: cache.clone(),
        semantic: daemon.config(0),
        search: SearchConfig::default(),
        checkout_retention: Duration::from_secs(3600),
        read_deny: Vec::new(),
        scans: false,
    }));
    checkout.configure_document_text(super::super::documents::Settings {
        cache: cache.clone(),
        model_storage: cache,
        read_deny: Vec::new(),
        scans: false,
    });
    let paused = || {
        let state = work.document_vectors.state.lock();
        !work.document_vectors.running.load(Ordering::Acquire)
            && state.retry.is_some()
            && state.progress.cause == Some(ON_BATTERY)
            && state.engine_paused()
    };
    wait_for(work, "idle document pause", paused);
    assert!(digest(work, "older.md").is_none());

    let edit = fixture.root().join("new.md");
    std::fs::write(&edit, "A new document written while idle work waits.").unwrap();
    fixture.note_paths(&[edit]);
    wait_for(work, "urgent document", || {
        paused() && digest(work, "new.md").is_some()
    });
    assert!(digest(work, "older.md").is_none());
}

#[test]
fn pictures_fill_only_the_places_that_documents_leave() {
    let files = |names: &[(&str, u32)]| -> Vec<_> {
        names
            .iter()
            .map(|(name, modified)| (PathBuf::from(name), *modified))
            .collect()
    };
    let documents = || files(&[("old.pdf", 1), ("new.pdf", 2)]);
    let pictures = || files(&[("icon.png", 90), ("beach.jpg", 80), ("dog.jpg", 70)]);
    let mut asked = 0;
    let mut chosen = |limits| -> Vec<_> {
        documents_before_pictures(documents(), pictures(), limits, |path| {
            asked += 1;
            path != Path::new("icon.png")
        })
        .into_iter()
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .collect()
    };
    assert_eq!(chosen((10, 1)), ["new.pdf", "old.pdf", "beach.jpg"]);
    assert_eq!(chosen((3, 9)), ["new.pdf", "old.pdf", "beach.jpg"]);
    assert_eq!(chosen((1, 9)), ["new.pdf"]);
    assert_eq!(asked, 4, "no picture is checked once its places are taken");
}
