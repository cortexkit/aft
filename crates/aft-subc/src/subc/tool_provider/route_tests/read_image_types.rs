use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{ImageFormat, Rgb, RgbImage};

const ROUTE: u16 = 41;

struct ReadRoute {
    executor: Arc<Executor>,
    routes: HashMap<RouteChannel, RouteIdentity>,
    metrics: Arc<DispatchPathMetrics>,
    corr: u64,
}

impl ReadRoute {
    fn new(root: &ProjectRootId, storage: &std::path::Path, broca: bool) -> Self {
        let session = if broca {
            "picture-broca"
        } else {
            "picture-other"
        };
        let mut identity = head_route(root, session);
        let data = Arc::get_mut(&mut identity.0).unwrap();
        data.tool_result_body = true;
        if !broca {
            let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal
            else {
                panic!("the fixture must use a bound principal");
            };
            *principal_id = Some("reserved:thalamus-harness".into());
        }
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), runner_head_ctx(root, storage)));
        Self {
            executor,
            routes: HashMap::from([(route_key(ROUTE, 1), identity)]),
            metrics: Arc::new(DispatchPathMetrics::new()),
            corr: 0,
        }
    }

    async fn read(&mut self, path: &str, image_types: Option<&Value>) -> Value {
        self.corr += 1;
        let mut body = json!({
            "op": "tool.call", "name": "read", "preset": "head", "arguments": {"path": path},
        });
        if let Some(types) = image_types {
            body["image_types"] = types.clone();
        }
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            ROUTE,
            1,
            self.corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame,
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let reply = exchange_decoded_with_actor(
            decoded,
            &self.routes,
            &self.executor,
            &self.metrics,
            |req, ctx| crate::commands::read::handle_read(&req, ctx),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{body}");
        assert_ne!(body["isError"], true, "{body}");
        body
    }
}

fn check_picture(body: &Value, mime: &str, format: ImageFormat, dimensions: (u32, u32)) {
    let content = body["content"].as_array().expect("typed tool result");
    let images: Vec<_> = content
        .iter()
        .filter(|part| part["type"] == "image")
        .collect();
    assert_eq!(images.len(), 1, "{body}");
    assert_eq!(images[0]["mimeType"], mime);
    let bytes = STANDARD
        .decode(images[0]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(image::guess_format(&bytes).unwrap(), format);
    let image = image::load_from_memory(&bytes).unwrap();
    assert_eq!((image.width(), image.height()), dimensions);
}

#[tokio::test]
async fn read_image_types_follows_the_contract_vectors_on_the_same_route() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_dir, root) = test_support::test_root("read-image-types");
    let storage = tempfile::tempdir().unwrap();
    let source = root.as_path().join("screen.png");
    RgbImage::from_pixel(1200, 900, Rgb([22, 38, 63]))
        .save(&source)
        .unwrap();
    let size = std::fs::metadata(source).unwrap().len();
    let size_note = if size < 1024 {
        format!("{size} bytes")
    } else {
        format!("{} KB", size.div_ceil(1024))
    };
    let vectors: Value =
        serde_json::from_str(cortexkit_role_tool_provider::vectors::CALL_IMAGE_TYPES_JSON).unwrap();
    for broca in [false, true] {
        let mut route = ReadRoute::new(&root, storage.path(), broca);
        for case in vectors["cases"].as_array().unwrap() {
            let body = route
                .read("screen.png", case["call"].get("image_types"))
                .await;
            match case["read"].as_array() {
                Some(types) if types.is_empty() => {
                    let parts = body["content"].as_array().unwrap();
                    assert!(parts.iter().all(|p| p["type"] == "text"), "{body}");
                    let text = parts[0]["text"].as_str().unwrap();
                    assert!(text.contains("This model can't see pictures."), "{text}");
                    assert!(text.contains(&size_note), "{text}");
                    assert!(!text.contains("scaled"), "{text}");
                }
                Some(types) if types.iter().any(|mime| mime == "image/webp") => {
                    check_picture(&body, "image/webp", ImageFormat::WebP, (1024, 768));
                }
                None if broca => {
                    check_picture(&body, "image/webp", ImageFormat::WebP, (1024, 768));
                }
                _ => check_picture(&body, "image/png", ImageFormat::Png, (1024, 768)),
            }
        }
    }
}

#[tokio::test]
async fn read_image_types_converts_excluded_original_types_to_png() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_dir, root) = test_support::test_root("read-image-types-conversion");
    let storage = tempfile::tempdir().unwrap();
    let mut route = ReadRoute::new(&root, storage.path(), true);
    let pixels = RgbImage::from_pixel(32, 24, Rgb([70, 99, 120]));
    for (name, mime, format) in [
        ("photo.jpg", "image/jpeg", ImageFormat::Jpeg),
        ("picture.webp", "image/webp", ImageFormat::WebP),
        ("picture.gif", "image/gif", ImageFormat::Gif),
    ] {
        pixels
            .save_with_format(root.as_path().join(name), format)
            .unwrap();
        let supported = route.read(name, Some(&json!(["image/png", mime]))).await;
        check_picture(&supported, mime, format, (32, 24));
        let unsupported = route.read(name, Some(&json!(["image/png"]))).await;
        check_picture(&unsupported, "image/png", ImageFormat::Png, (32, 24));
        let legacy = route.read(name, None).await;
        check_picture(&legacy, mime, format, (32, 24));
    }
}
