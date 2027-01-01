use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::helpers::{canonicalize_like_product, AftProcess};

#[cfg(unix)]
pub(crate) mod service;

// Every wait ends as soon as its event comes. macOS checks a new program before
// its first start, which takes longer than ten seconds for a debug build.
const DEADLINE: Duration = Duration::from_secs(60);
const SOURCE: &str = "pub fn rotate_access_token() -> bool { true }\n";

struct Fixture {
    home: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        use aft_base::process_spawn::CommandExt as _;

        let home = tempfile::tempdir().unwrap();
        let root = canonicalize_like_product(home.path()).join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("token.rs"), SOURCE).unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "token.rs"],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            let output = Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", home.path().join("absent-gitconfig"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output_locked()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        }
        Self { home, root }
    }

    fn config_home(&self) -> PathBuf {
        self.home.path().join("config")
    }

    fn data_home(&self) -> PathBuf {
        self.home.path().join("data")
    }

    fn user_file(&self) -> PathBuf {
        self.config_home().join("cortexkit/aft.jsonc")
    }

    fn write_user_file(&self, user: &Value) {
        let file = self.user_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        // The plugin sends the file text, including JSONC, rather than a parsed object.
        fs::write(file, format!("// Shared settings\n{user:#}")).unwrap();
    }

    fn standalone(&self, extra_env: &[(&str, &OsStr)]) -> AftProcess {
        let config = self.config_home();
        let data = self.data_home();
        let mut env = vec![
            ("XDG_CONFIG_HOME", config.as_os_str()),
            ("XDG_DATA_HOME", data.as_os_str()),
            ("NO_PROXY", OsStr::new("127.0.0.1")),
        ];
        env.extend_from_slice(extra_env);
        AftProcess::spawn_with_semantic_env_without(&env, &["AFT_STORAGE_DIR", "AFT_CACHE_DIR"])
    }

    fn configure(&self, aft: &mut AftProcess) -> Value {
        let user_file = self.user_file();
        let config = fs::read_to_string(&user_file).map_or_else(
            |_| json!([]),
            |doc| json!([{"tier": "user", "source": user_file, "doc": doc}]),
        );
        aft.send_with_timeout(
            &json!({"id":"configure", "command":"configure", "harness":"opencode",
                "project_root":self.root, "config":config})
            .to_string(),
            DEADLINE,
        )
    }
}

fn standalone_call(aft: &mut AftProcess, command: &str, params: Value) -> Value {
    aft.send_with_timeout(
        &json!({"id":command, "command":command, "params":params}).to_string(),
        DEADLINE,
    )
}

#[test]
fn standalone_vault_key_rejects_the_configure_request() {
    let fixture = Fixture::new();
    fixture.write_user_file(&json!({
        "indexes": {"semantic": false, "trigram": false},
        "semantic": {"backend":"openai_compatible", "model":"fixture-embedding",
            "base_url":"http://127.0.0.1:1", "api_key":"{vault:fixture-credential}"},
    }));
    let mut aft = fixture.standalone(&[]);
    let rejected = fixture.configure(&mut aft);
    assert_eq!(rejected["success"], false, "{rejected:#}");
    assert_eq!(rejected["code"], "config_rejected", "{rejected:#}");
    assert!(
        rejected.to_string().contains("needs the CortexKit stack"),
        "{rejected:#}"
    );
    let read_token = |aft: &mut AftProcess| {
        aft.send_with_timeout(
            &json!({"id":"read-token", "command":"tool_call", "name":"read",
                "arguments":{"path":"token.rs"}})
            .to_string(),
            DEADLINE,
        )
    };
    let status = standalone_call(&mut aft, "status", json!({}));
    let read = read_token(&mut aft);
    assert_eq!(read["success"], false, "{read:#}");
    assert!(!read.to_string().contains(SOURCE.trim()), "{read:#}");

    fixture.write_user_file(&json!({"indexes":{"semantic":false,"trigram":false}}));
    let configured = fixture.configure(&mut aft);
    assert_eq!(
        configured["success"], true,
        "{configured:#}; before retry: {status:#}"
    );
    let status = standalone_call(&mut aft, "status", json!({}));
    assert_eq!(status["features"]["semantic_search"], false, "{status:#}");
    let read = read_token(&mut aft);
    assert!(read.to_string().contains(SOURCE.trim()), "{read:#}");
    assert!(aft.shutdown().success());
}

#[test]
fn explicit_fastembed_preserves_the_default_fingerprint_and_family() {
    use aft_base::config_resolve::resolve_config_for_harness;
    use aft_base::harness::Harness;
    use aft_base::subc_config::PreparedBindConfig;
    use aft_index::data_layer::{
        checkout::Planes,
        runtime::bind_foreground,
        vectors::{FillBudget, Producer, VectorPlane},
    };
    use aft_index::semantic_index::SemanticIndexFingerprint;

    let fixture = Fixture::new();
    let user = fixture.user_file();
    assert!(!user.exists());
    // As in the plugin, an absent user file means no user tier on configure.
    let standalone = resolve_config_for_harness(&[], Some(&Harness::Opencode));
    assert!(standalone.errors.is_empty(), "{:?}", standalone.errors);
    fixture.write_user_file(&json!({"semantic":{"backend":"fastembed"}}));
    let service = PreparedBindConfig::read(Some(&user), &fixture.root, &Harness::Opencode).unwrap();
    let config = service.resolved();
    assert!(standalone.config.indexes.semantic && config.indexes.semantic);
    let fingerprint = |config: &aft_base::config::Config| {
        SemanticIndexFingerprint::for_config_dimension(&config.semantic, 384)
    };
    let standalone_fp = fingerprint(&standalone.config);
    let service_fp = fingerprint(config);
    assert_eq!(standalone_fp.backend, "fastembed");
    assert_eq!(standalone_fp.model, "all-MiniLM-L6-v2");
    assert_eq!(standalone_fp, service_fp);
    assert_eq!(
        Producer::from_fingerprint(&standalone_fp).model(),
        Producer::from_fingerprint(&service_fp).model()
    );

    let storage_for = |config: &aft_base::config::Config| {
        assert!(config.storage_dir.is_none() && config.cache_storage_dir().is_none());
        aft_base::storage_path::storage_dir_from_test_environment(&|name| {
            (name == "XDG_DATA_HOME").then(|| fixture.data_home().into_os_string())
        })
    };
    let standalone_storage = storage_for(&standalone.config);
    let service_storage = storage_for(config);
    assert_eq!(
        standalone_storage,
        fixture.data_home().join("cortexkit/aft")
    );
    assert_eq!(standalone_storage, service_storage);
    let planes = Planes {
        text: true,
        callgraph: false,
    };
    let old = Arc::new(bind_foreground(&fixture.root, &standalone_storage, planes).unwrap());
    old.build().unwrap();
    let family_dir = old.family_dir().to_path_buf();
    assert_eq!(
        family_dir.parent().unwrap(),
        standalone_storage.join("data")
    );
    let built = VectorPlane::new(old, Producer::from_fingerprint(&standalone_fp), 100)
        .fill(
            &mut |texts| Ok(vec![vec![1.0; 384]; texts.len()]),
            FillBudget::default(),
            &mut |_| {},
        )
        .unwrap();
    assert!(built.chunks_embedded > 0);
    let moved = Arc::new(bind_foreground(&fixture.root, &service_storage, planes).unwrap());
    assert_eq!(family_dir, moved.family_dir());
    // The local model is replaced only at the embedding callback. The plane
    // still has to find the persisted vectors under the resolved identity.
    let reused = VectorPlane::new(moved, Producer::from_fingerprint(&service_fp), 100)
        .fill(
            &mut |texts| panic!("moved plane tried to embed {texts:?}"),
            FillBudget::default(),
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(reused.files_left, 0);
}
