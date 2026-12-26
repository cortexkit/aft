use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};

const SET: &str = "aft-provider-views-read-picture-v1";
const README: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../aft/tests/fixtures/tool_views/aft-provider-views-read-picture-v1/README.md"
));

pub(super) struct Attachment {
    info: Value,
    bytes: Vec<u8>,
}

pub(super) fn attachments(reply: &Value) -> Vec<Attachment> {
    reply["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|file| file["kind"] == "image")
        .map(|file| {
            let bytes = STANDARD.decode(file["data"].as_str().unwrap()).unwrap();
            Attachment {
                info: json!({
                    "id": format!("{:x}", Sha256::digest(&bytes)),
                    "mime": file["mime"], "bytes": bytes.len(),
                    "width": file["width"], "height": file["height"],
                }),
                bytes,
            }
        })
        .collect()
}

#[test]
#[ignore = "records the read picture sample set from native handlers"]
fn record_read_picture_samples() {
    let project = Project::new();
    let mut cases = ["read-picture", "read-picture-without-media"].map(|name| {
        project.call(
            name,
            "read",
            json!({"path":"docs/shot.png"}),
            row("shot.png", Some("docs"), "4×3"),
        )
    });
    for case in &cases {
        assert_eq!(case.pictures.len(), 1, "{}", case.name);
        assert_eq!(case.pictures[0].info["mime"], "image/png");
        assert_eq!(case.body(DisplayKind::Record)["readKind"], "picture");
        assert!(
            case.reply.starts_with("Read image attachment"),
            "{}",
            case.reply
        );
    }
    // Older transcripts can retain the record and text but have no media references.
    cases[1].pictures.clear();

    let root = std::env::var_os("AFT_READ_PICTURE_SAMPLES_OUT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            crate::test_support::manifest_dir()
                .join("../aft/tests/fixtures/tool_views")
                .join(SET)
        });
    let pin = read_side_pin("read").unwrap();
    let reply = crate::subc::tool_views::answer(json!({"pins":[pin]})).unwrap();
    let mut problems = Vec::new();
    let mut samples = Vec::new();
    let mut evaluations = 0;
    for case in &cases {
        let media = Value::Array(case.pictures.iter().map(|file| file.info.clone()).collect());
        evaluations += check(case, &mut problems, Some(&media));
        samples.push(media);
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    let views = root.join("tool-views");
    std::fs::create_dir_all(&views).unwrap();
    std::fs::write(
        views.join(format!("{}.json", pin.replace(':', "_"))),
        serde_json::to_vec(&reply).unwrap(),
    )
    .unwrap();
    for (case, media) in cases.iter().zip(samples) {
        let directory = root.join("calls").join(case.name);
        write_call(&directory, case);
        write_json(&directory.join("media.json"), &media);
        if let [picture] = case.pictures.as_slice() {
            std::fs::write(directory.join("picture.png"), &picture.bytes).unwrap();
        }
    }
    std::fs::write(root.join("README.md"), README).unwrap();
    let sums = write_sums(&root);
    println!(
        "recorded {} cases, {evaluations} evaluations in {}",
        cases.len(),
        root.display()
    );
    println!("SHA256SUMS sha256: {sums}");
}
