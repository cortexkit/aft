use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use aft_index::data_layer::checkout::{Checkout, DataLayer};
use aft_store::family::{Publication, PublishSync};
use aft_store::ids::{Digest128, FamilyId, SegmentId};
use aft_store::vector::{ModelIdentity, TextDigest, VectorSectionsBuilder, VectorSegment};
use aft_store::{BlockCache, Family};
use serde_json::{json, Value};

use crate::test_helpers::aft_binary;

struct Fixture {
    root: tempfile::TempDir,
    storage: PathBuf,
    config: PathBuf,
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("storage");
        let config = root.path().join("config");
        Self {
            root,
            storage,
            config,
        }
    }

    fn run(&self, args: &[&str], ort: Option<&Path>) -> std::process::Output {
        let mut command = Command::new(aft_binary::aft_binary());
        command
            .current_dir(self.root.path())
            .env_clear()
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("APPDATA", &self.config)
            .env("LOCALAPPDATA", self.root.path().join("local"))
            .env("XDG_CONFIG_HOME", &self.config)
            .env("AFT_STORAGE_DIR", &self.storage)
            .args(["cache", "clean-local-model"])
            .args(args);
        if let Some(ort) = ort {
            command.env("ORT_DYLIB_PATH", ort);
        }
        command.output().unwrap()
    }

    fn json(&self, yes: bool, code: i32) -> Value {
        let args: &[_] = if yes {
            &["--yes", "--json"]
        } else {
            &["--json"]
        };
        let output = self.run(args, None);
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn model(&self) -> PathBuf {
        let path = self.storage.join("semantic/models/test/data.onnx");
        write(&path, b"test model");
        path
    }

    fn runtime(&self) -> (PathBuf, u64) {
        let runtime = self.storage.join("onnxruntime/1.2.3");
        let library = runtime.join("library");
        let marker = br#"{"version":"1.2.3","installedAt":"2026-01-01","sha256":"test"}"#;
        write(&library, b"test runtime");
        write(&runtime.join(".aft-onnx-installed"), marker);
        let bytes = fs::metadata(&library).unwrap().len() + marker.len() as u64;
        (library, bytes)
    }

    fn family(&self) -> Family {
        family_at(&self.storage)
    }
}

fn family_at(root: &Path) -> Family {
    let id = FamilyId::from_digest(Digest128::of(b"cache clean-local-model demo"));
    Family::open(&root.join("data").join(id.digest().to_string()), id).unwrap()
}

fn vectors(family: &Family, name: &str, revision: &str) -> (SegmentId, PathBuf, u64) {
    let mut builder = VectorSectionsBuilder::new(ModelIdentity {
        name: name.into(),
        revision: revision.into(),
        dimensions: 2,
        normalized: false,
        text_template: 1,
        chunk_template: 2,
    })
    .unwrap();
    builder
        .add_vector(TextDigest::of(b"hello"), &[1.0, 0.0])
        .unwrap();
    let mut writer = family.try_write().unwrap().unwrap();
    let mut pending = writer.create_segment().unwrap();
    builder.write(pending.writer()).unwrap();
    let id = writer.finish_segment(pending).unwrap();
    let publication = writer
        .publish(&Publication {
            add_segments: vec![id],
            ..Publication::default()
        })
        .unwrap();
    assert_eq!(publication.sync, PublishSync::Synced);
    let path = family.dir().join("segments").join(format!("{id}.seg"));
    let len = fs::metadata(&path).unwrap().len();
    (id, path, len)
}

const LOCAL: &str = r#"{"backend":"fastembed"}"#;

#[test]
fn durable_and_configured_caches_report_one_vector_total() {
    let f = Fixture::new();
    let config = f.config.join("cortexkit");
    let shared = f.root.path().join("shared-cache/aft");
    let module = f.root.path().join("module-cache/aft");
    let ignored = f.root.path().join("ignored-harness-cache/aft");
    write(
        &config.join("aft.jsonc"),
        br#"{
            "storage":{"cache_dir":{"kind":"dir","path":"~/shared-cache"}},
            "harnesses":{"pi":{"storage":{"cache_dir":{"kind":"dir","path":"~/ignored-harness-cache"}}}}
        }"#,
    );
    write(
        &config.join("aft.module.jsonc"),
        br#"{"storage":{"cache_dir":{"kind":"dir","path":"~/module-cache"}}}"#,
    );

    let (_, durable_vectors, durable_bytes) = vectors(&f.family(), "durable", LOCAL);
    let (_, shared_vectors, shared_bytes) = vectors(&family_at(&shared), "shared", LOCAL);
    let (_, module_vectors, module_bytes) = vectors(&family_at(&module), "module", LOCAL);
    let (_, ignored_vectors, _) = vectors(&family_at(&ignored), "ignored harness", LOCAL);
    let model = shared.join("semantic/models/test/data.onnx");
    write(&model, b"model on separate disk");
    let model_bytes = fs::metadata(&model).unwrap().len();
    let vectors_bytes = durable_bytes + shared_bytes + module_bytes;
    let expected = json!([
        {"what":"vectors", "bytes": vectors_bytes},
        {"what":"model", "bytes": model_bytes}
    ]);
    assert_eq!(
        f.json(false, 0),
        json!({
            "would_remove": expected, "kept": [], "freed_bytes": vectors_bytes + model_bytes
        })
    );
    let files = [durable_vectors, shared_vectors, module_vectors, model];
    assert!(files.iter().all(|path| path.exists()));
    assert_eq!(
        f.json(true, 0),
        json!({
            "removed": expected, "kept": [], "freed_bytes": vectors_bytes + model_bytes
        })
    );
    assert!(files.iter().all(|path| !path.exists()));
    assert!(ignored_vectors.exists());
}

#[test]
fn an_absent_or_unexpandable_cache_folder_is_kept_without_being_created() {
    let f = Fixture::new();
    let config = f.config.join("cortexkit");
    write(
        &config.join("aft.jsonc"),
        br#"{"storage":{"cache_dir":{"kind":"dir","path":"~/not-mounted"}}}"#,
    );
    write(
        &config.join("aft.module.jsonc"),
        br#"{"storage":{"cache_dir":{"kind":"dir","path":"not-absolute"}}}"#,
    );
    let result = f.json(true, 0);
    assert_eq!(result["removed"], json!([]));
    assert_eq!(result["freed_bytes"], 0);
    let kept = result["kept"].as_array().unwrap();
    assert_eq!(kept.len(), 4, "{result}");
    for what in ["vectors", "model"] {
        assert!(kept.iter().any(|entry| {
            let reason = entry["reason"].as_str().unwrap();
            entry["what"] == what
                && reason.contains("not-mounted")
                && reason.contains("isn't there now")
        }));
        assert!(kept.iter().any(|entry| {
            let reason = entry["reason"].as_str().unwrap();
            entry["what"] == what
                && reason.contains("not-absolute")
                && reason.contains("path must be absolute")
        }));
    }
    assert!(!f.storage.exists());
    assert!(!f.root.path().join("not-mounted").exists());
    assert!(!f.root.path().join("not-absolute").exists());
}

#[test]
fn each_part_alone_and_all_together_can_be_previewed_and_removed_once() {
    for parts in [1, 2, 4, 7] {
        let f = Fixture::new();
        let mut removals = Vec::new();
        let mut files = Vec::new();
        if parts & 1 != 0 {
            let path = f.model();
            removals.push(json!({"what":"model", "bytes": fs::metadata(&path).unwrap().len()}));
            files.push(path);
        }
        if parts & 2 != 0 {
            let (path, bytes) = f.runtime();
            removals.push(json!({"what":"runtime", "bytes":bytes}));
            files.push(path);
        }
        let family = (parts & 4 != 0).then(|| f.family());
        if let Some(family) = &family {
            let (_, path, bytes) = vectors(family, "historical-local-model", LOCAL);
            removals.push(json!({"what":"vectors", "bytes":bytes}));
            files.push(path);
        }
        let total: u64 = removals
            .iter()
            .map(|part| part["bytes"].as_u64().unwrap())
            .sum();
        let generation = family
            .as_ref()
            .map(|family| family.snapshot().unwrap().generation());
        assert_eq!(
            f.json(false, 0),
            json!({"would_remove":removals,"kept":[],"freed_bytes":total})
        );
        assert!(files.iter().all(|path| path.is_file()));
        assert_eq!(
            generation,
            family
                .as_ref()
                .map(|family| family.snapshot().unwrap().generation())
        );
        assert_eq!(
            f.json(true, 0),
            json!({"removed":removals,"kept":[],"freed_bytes":total})
        );
        assert!(files.iter().all(|path| !path.exists()));
        assert_eq!(
            f.json(true, 0),
            json!({"removed":[],"kept":[],"freed_bytes":0})
        );
    }
}

#[test]
fn explicit_fastembed_and_unreadable_settings_veto_every_part() {
    for (name, doc, reason) in [
        (
            "aft.jsonc",
            Some(r#"{ "semantic": { "backend": "fastembed" } }"#),
            "FastEmbed",
        ),
        (
            "aft.module.jsonc",
            Some("{ // module settings\n\"semantic\": {\"backend\": \"fastembed\"}, }"),
            "FastEmbed",
        ),
        (
            "aft.jsonc",
            Some(
                r#"{"semantic":{"backend":"synapse"}, "harnesses":{"pi":{"semantic":{"backend":"fastembed"}}}}"#,
            ),
            "FastEmbed",
        ),
        ("aft.module.jsonc", None, "could not read settings"),
    ] {
        let f = Fixture::new();
        let path = f.config.join("cortexkit").join(name);
        if let Some(doc) = doc {
            write(&path, doc);
        } else {
            fs::create_dir_all(&path).unwrap();
        }
        let model = f.model();
        let (runtime, _) = f.runtime();
        let (_, vectors, _) = vectors(&f.family(), "local", LOCAL);
        let result = f.json(true, 0);
        assert_eq!(result["removed"], json!([]));
        assert_eq!(result["freed_bytes"], 0);
        let kept = result["kept"].as_array().unwrap();
        assert_eq!(kept.len(), 3);
        for (entry, what) in kept.iter().zip(["model", "runtime", "vectors"]) {
            assert_eq!(entry["what"], what);
            let message = entry["reason"].as_str().unwrap();
            assert!(
                message.contains(name) && message.contains(reason),
                "{message}"
            );
        }
        assert!(model.exists() && runtime.exists() && vectors.exists());
    }
}

#[test]
fn busy_family_does_not_stop_cleanup_of_other_parts() {
    let f = Fixture::new();
    let model = f.model();
    let family = f.family();
    let (_, vector, _) = vectors(&family, "local", LOCAL);
    // The test process and the CLI child contend for the real writer lock.
    let writer = family.try_write().unwrap().unwrap();
    let report = f.json(true, 1);
    assert_eq!(report["removed"][0]["what"], "model");
    assert_eq!(report["kept"][0]["what"], "vectors");
    assert!(report["kept"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("writer lock is busy"));
    assert!(!model.exists() && vector.exists());
    drop(writer);
    assert_eq!(f.json(true, 0)["removed"][0]["what"], "vectors");
    assert!(!vector.exists());
}

#[test]
fn leased_vectors_are_unpublished_but_reclaimed_only_after_the_reader_releases_them() {
    let f = Fixture::new();
    let family = f.family();
    let (id, path, bytes) = vectors(&family, "local", LOCAL);
    let reader = family.snapshot().unwrap();
    assert!(reader.manifest().segment(id).is_some());
    let kept = f.json(true, 1);
    assert_eq!(kept["removed"], json!([]));
    assert_eq!(kept["freed_bytes"], 0);
    assert!(kept["kept"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("still in use"));
    assert!(family.snapshot().unwrap().manifest().segment(id).is_none());
    let segment = reader
        .open_segment(
            id,
            &aft_store::vector::KNOWN,
            Arc::new(BlockCache::new(1 << 20)),
        )
        .unwrap();
    let data = VectorSegment::open(&segment).unwrap().unwrap();
    assert_eq!(data.vector(0).unwrap().as_slice(), &[1.0, 0.0]);
    assert!(path.exists());
    drop(segment);
    drop(reader);
    assert_eq!(f.json(true, 0)["freed_bytes"], bytes);
    assert!(!path.exists());
}

#[test]
fn other_backends_unknown_revisions_and_text_and_call_graph_stay_readable() {
    use aft_index::data_layer::callgraph_store_adapter::callers_result;
    use aft_store::text::{plan_pattern, Scope};

    let f = Fixture::new();
    let family = f.family();
    let repo = f.root.path().join("project");
    write(&repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n");
    write(
        &repo.join("src/lib.rs"),
        "mod util;\npub fn caller() { util::callee(); }\n",
    );
    let callee = repo.join("src/util.rs");
    write(&callee, "pub fn callee() {}\n");
    let bind = || {
        Checkout::bind(
            Arc::new(DataLayer::new(8 << 20, 2)),
            family.dir(),
            family.id(),
            &repo,
        )
        .unwrap()
    };
    bind().build().unwrap();
    let (local, _, _) = vectors(&family, "historical-name", LOCAL);
    let (remote, remote_path, _) = vectors(&family, "current", r#"{"backend":"synapse"}"#);
    let (unknown, unknown_path, _) =
        vectors(&family, "all-MiniLM-L6-v2", "revision without a backend");
    let answers = || {
        let checkout = bind();
        let view = checkout.view().unwrap();
        let text = view
            .text_candidates(&plan_pattern("pub fn caller", false).unwrap(), Scope::All)
            .unwrap();
        let graph = callers_result(&view.callgraph(), &callee, "callee", 1, true).unwrap();
        (text, format!("{:?}", graph.callers))
    };
    let before = answers();
    assert!(before.0.contains(&b"src/lib.rs".to_vec()), "{before:?}");
    assert!(
        before.1.contains("src/lib.rs") || before.1.contains("src\\\\lib.rs"),
        "{before:?}"
    );
    let remote_bytes = fs::read(&remote_path).unwrap();
    let unknown_bytes = fs::read(&unknown_path).unwrap();
    let report = f.json(true, 0);
    assert_eq!(report["removed"][0]["what"], "vectors");
    let current = family.snapshot().unwrap();
    assert!(current.manifest().segment(local).is_none());
    assert!(current.manifest().segment(remote).is_some());
    assert!(current.manifest().segment(unknown).is_some());
    assert_eq!(fs::read(remote_path).unwrap(), remote_bytes);
    assert_eq!(fs::read(unknown_path).unwrap(), unknown_bytes);
    assert_eq!(answers(), before);
}

#[test]
fn only_marked_runtime_versions_outside_the_override_are_removed() {
    let f = Fixture::new();
    let (runtime, bytes) = f.runtime();
    let foreign = f.storage.join("onnxruntime/2.0.0/library");
    write(&foreign, "not installed by AFT");
    let output = f.run(&["--yes", "--json"], Some(&runtime));
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["freed_bytes"], 0);
    let kept = report["kept"].as_array().unwrap();
    assert_eq!(kept.len(), 2);
    assert!(kept
        .iter()
        .any(|entry| entry["reason"].as_str().unwrap().contains("ORT_DYLIB_PATH")));
    assert!(kept.iter().any(|entry| entry["reason"]
        .as_str()
        .unwrap()
        .contains("no AFT installer marker")));
    assert!(runtime.exists() && foreign.exists());
    let external = f.root.path().join("external-ort");
    write(&external, "system runtime");
    let output = f.run(&["--yes", "--json"], Some(&external));
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["freed_bytes"], bytes);
    assert!(!runtime.exists() && foreign.exists() && external.exists());
}

#[cfg(unix)]
#[test]
fn a_link_in_place_of_the_model_does_not_reach_external_files() {
    let f = Fixture::new();
    let outside = f.root.path().join("elsewhere");
    write(&outside.join("do-not-delete"), "outside the cache");
    let link = f.storage.join("semantic/models");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let report = f.json(true, 1);
    assert_eq!(report["kept"][0]["what"], "model");
    assert_eq!(report["freed_bytes"], 0);
    assert!(link.is_symlink() && outside.join("do-not-delete").is_file());
}

#[test]
fn help_and_invalid_arguments_are_handled_without_touching_storage() {
    let f = Fixture::new();
    let output = f.run(&["--help"], None);
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(
        help.starts_with("Usage: aft cache clean-local-model [options]"),
        "{help}"
    );
    assert!(help.contains("--yes") && help.contains("--json"), "{help}");
    for args in [
        ["--yes", "--yes"],
        ["--yes", "--bad"],
        ["not-a-flag", "--yes"],
    ] {
        assert_eq!(f.run(&args, None).status.code(), Some(2), "{args:?}");
    }
    assert!(!f.storage.exists());
}
