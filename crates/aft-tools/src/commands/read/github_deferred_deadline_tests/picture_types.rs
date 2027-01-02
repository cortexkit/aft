use super::*;

#[test]
fn github_read_image_types_survive_the_deferred_reply_and_set_fetch_policy() {
    use std::sync::atomic::AtomicUsize;

    struct Images(Vec<u8>, AtomicUsize);

    impl GithubImageDownloader for Images {
        fn download(
            &self,
            url: &url::Url,
            _maximum_bytes: usize,
        ) -> Result<Option<DownloadedGithubImage>, String> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(Some(DownloadedGithubImage {
                final_url: url.clone(),
                mime: "image/jpeg".into(),
                bytes: self.0.clone(),
            }))
        }
    }

    struct HeldDocument(Mutex<std::sync::mpsc::Receiver<()>>);

    impl GithubFetcher for HeldDocument {
        fn fetch(&self, _: &GithubFetchRequest) -> Result<GithubDocument, GithubReadError> {
            self.0.lock().unwrap().recv().unwrap();
            Ok(GithubDocument {
                body: "Fixture text. https://user-images.githubusercontent.com/1/photo.jpg".into(),
                ..fixture_pull_request()
            })
        }
    }

    let _decoder_guard = super::super::tests::image_decoder_test_guard();
    let image = image::DynamicImage::ImageRgb8(image::RgbImage::new(32, 24));
    let downloader = Arc::new(Images(
        image_encode::encode_jpeg(&image).unwrap(),
        AtomicUsize::new(0),
    ));
    for (types, expected_downloads) in [
        (serde_json::json!([]), 0),
        (serde_json::json!(["image/png"]), 1),
    ] {
        let storage = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.project_root = Some(root.path().to_path_buf());
        config.storage_dir = Some(storage.path().to_path_buf());
        config.github.read = true;
        let ctx = crate::test_context(Box::new(crate::language::StubProvider), config);
        let (release, held) = std::sync::mpsc::channel();
        let database = storage.path().join("aft.db");
        GITHUB_READ_ENGINES.lock().unwrap().insert(
            database.clone(),
            Arc::new(GithubReadEngine::new(
                sqlite_cache_store(&database),
                Arc::new(HeldDocument(Mutex::new(held))),
                downloader.clone(),
                Arc::new(FixedClock),
            )),
        );
        // The negotiated list takes priority over a conflicting legacy hint.
        let req = serde_json::from_value(serde_json::json!({
            "id": "github-image-types", "command": "read", "file": "pr://owner/repo/1",
            "vision_capability": types == serde_json::json!([]),
        }))
        .unwrap();
        let DispatchOutcome::Deferred(mut pending) = ({
            let _types =
                crate::call_image_types::enter(crate::call_image_types::ImageTypes::from_call(
                    &serde_json::json!({"image_types": types}),
                ));
            build_read_outcome(req, &ctx)
        }) else {
            panic!("the held document must reply later");
        };
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let response = loop {
            if let Some(response) = (pending.poll)(&ctx) {
                break response;
            }
            assert!(Instant::now() < deadline, "GitHub read did not finish");
            std::thread::sleep(Duration::from_millis(5));
        };
        GITHUB_READ_ENGINES.lock().unwrap().remove(&database);
        assert!(response.success, "{:?}", response.data);
        assert!(response.data["content"]
            .as_str()
            .unwrap()
            .contains("Fixture text."));
        assert_eq!(downloader.1.load(Ordering::Relaxed), expected_downloads);
        if expected_downloads == 0 {
            assert_eq!(response.data["attachments"], serde_json::json!([]));
        } else {
            let attachment = &response.data["attachments"][0];
            assert_eq!(attachment["mime"], "image/png");
            assert_eq!(attachment["source_mime"], "image/jpeg");
            assert_eq!(
                attachment["alt"],
                "https://user-images.githubusercontent.com/1/photo.jpg"
            );
        }
    }
}
