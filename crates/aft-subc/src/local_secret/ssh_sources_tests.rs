use super::cards::{PendingCard, Withdrawal};
use super::sealed_text::SealedText;
use super::statement::fake::{Duration, Record, StrictVault};
use crate::local_secret::statement::SshTarget;
use crate::secret::vault::Material;
#[cfg(target_os = "linux")]
use crate::secret::vault::SecretUseTransport;
use aft_engine::local_secret::approval::{ApprovalFuture, Consent, Context, Result};
use aft_engine::local_secret::known_hosts::{put_string, Reader};
use aft_engine::local_secret::refusal::{NothingGiven, Program, Refusal};
use aft_engine::local_secret::ssh_agent::{Backend, BackendFuture, Identity, Login};
use aft_engine::local_secret::ssh_sources::{sign_private_for_test as sign_private, *};
use base64::Engine as _;
use serde_json::{json, Value};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use subc_protocol::scope::ScopeStamp;
#[cfg(target_os = "linux")]
use zeroize::Zeroizing;

fn scratch() -> tempfile::TempDir {
    if let Some(root) = std::env::var_os("AFT_SSH_PROOF_DIR") {
        return tempfile::tempdir_in(root).unwrap();
    }
    let root = crate::test_support::manifest_dir().join("../../target/scratch");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root).unwrap()
}
fn key() -> ssh_key::PrivateKey {
    ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519).unwrap()
}
fn public(key: &ssh_key::PrivateKey) -> Vec<u8> {
    key.public_key().to_bytes().unwrap()
}
pub(super) fn encrypted(path: &Path, key: &ssh_key::PrivateKey) {
    let encrypted = key
        .encrypt(&mut rand::rngs::OsRng, b"correct passphrase")
        .unwrap();
    std::fs::write(
        path,
        encrypted
            .to_openssh(ssh_key::LineEnding::LF)
            .unwrap()
            .as_bytes(),
    )
    .unwrap();
}
fn login(root: &Path, host: &str) -> Login {
    Login {
        target: SshTarget {
            user: "alice".into(),
            host: host.into(),
            port: 22,
        },
        argv: vec![
            "/usr/bin/ssh".into(),
            "-o".into(),
            "BatchMode=yes".into(),
            format!("alice@{host}"),
            "a b".into(),
        ],
        cwd: root.to_owned(),
        identity_files: Vec::new(),
    }
}
fn payload(login: &Login, public_key: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    put_string(&mut data, b"bound session");
    data.push(50);
    put_string(&mut data, login.target.user.as_bytes());
    put_string(&mut data, b"ssh-connection");
    put_string(&mut data, b"publickey");
    data.push(1);
    put_string(&mut data, b"ssh-ed25519");
    put_string(&mut data, public_key);
    data
}

struct AgentKeys(Vec<ssh_key::PrivateKey>, AtomicUsize);
impl UserAgent for AgentKeys {
    fn identities(&self) -> BackendFuture<'_, Vec<Identity>> {
        Box::pin(async {
            Ok(self
                .0
                .iter()
                .map(|key| Identity {
                    public_key: public(key),
                    comment: "user agent".into(),
                })
                .collect())
        })
    }
    fn sign<'a>(
        &'a self,
        key: &'a [u8],
        data: &'a [u8],
        flags: u32,
    ) -> BackendFuture<'a, Material> {
        Box::pin(async move {
            self.1.fetch_add(1, Ordering::SeqCst);
            let private = self
                .0
                .iter()
                .find(|k| public(k) == key)
                .ok_or(Refusal::SecretNotDelivered)?;
            Ok(Material::new(sign_private(private, data, flags)?))
        })
    }
}
struct Enrolled(Vec<(SshTarget, VaultKey)>);
impl EnrolledKeys for Enrolled {
    fn identities<'a>(&'a self, target: &'a SshTarget) -> BackendFuture<'a, Vec<VaultKey>> {
        Box::pin(async move {
            Ok(self
                .0
                .iter()
                .filter(|(t, _)| t == target)
                .map(|(_, k)| k.clone())
                .collect())
        })
    }
}

/// The answer of a card's text field `input`, as the person's device seals it.
pub(super) fn sealed_passphrase(input: &Value, card: &str, passphrase: &[u8]) -> Value {
    use hpke::{aead::ChaCha20Poly1305, kdf::HkdfSha256, kem::X25519HkdfSha256};
    use hpke::{Deserializable, Serializable};
    let encoding = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let bytes = encoding
        .decode(input["hpke"]["public_key"].as_str().unwrap())
        .unwrap();
    let recipient = <X25519HkdfSha256 as hpke::Kem>::PublicKey::from_bytes(&bytes).unwrap();
    let info = format!(
        "{{\"card\":\"{card}\",\"field\":\"passphrase\",\"round\":0,\"v\":\"ck-sealed-text/v1\"}}"
    );
    let (enc, mut sender) =
        hpke::setup_sender::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256, _>(
            &hpke::OpModeS::Base,
            &recipient,
            info.as_bytes(),
            &mut rand::rngs::OsRng,
        )
        .unwrap();
    let ciphertext = sender.seal(passphrase, &[]).unwrap();
    json!([{
        "id":"passphrase",
        "enc":encoding.encode(enc.to_bytes()),
        "ciphertext":encoding.encode(ciphertext)
    }])
}

struct Cards {
    requests: Mutex<Vec<Value>>,
    answers: Mutex<Vec<Value>>,
    choice: Mutex<String>,
    passphrase: Mutex<Vec<u8>>,
    action: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    vault: Arc<StrictVault>,
}
impl Consent for Cards {
    fn request<'a>(
        &'a self,
        params: Value,
        _: Option<&'a SealedText>,
    ) -> ApprovalFuture<'a, String> {
        Box::pin(async move {
            super::approval::validate_filed_card(&params)
                .map_err(|_| Refusal::SecretNotDelivered)?;
            let mut requests = self.requests.lock().unwrap();
            let id = format!("el_{}", requests.len() + 1);
            let mut answer = json!({"kind":"consent", "state":"answered", "elicitation_id":id,"round":0,"answered_choice_id":self.choice.lock().unwrap().clone()});
            if let Some(input) = params.get("inputs").and_then(|v| v.get(0)) {
                answer["answered_choice_id"] = json!("send");
                answer["answer_inputs"] =
                    sealed_passphrase(input, &id, &self.passphrase.lock().unwrap());
            }
            if params["kind"] == "secret_use" {
                let request = params["secret_use"]["items"][0]["request_id"]
                    .as_str()
                    .unwrap();
                self.vault.approve(request, Duration::Hour).unwrap();
                answer = json!({"kind":"secret_use","state":"answered","secret_use_answer":{"items":[{"request_id":request,"decision":"allow"}],"duration":"hour"}});
            }
            requests.push(params);
            self.answers.lock().unwrap().push(answer);
            if let Some(action) = self.action.lock().unwrap().take() {
                action();
            }
            Ok(id)
        })
    }
    fn read<'a>(&'a self, id: &'a str, _: bool) -> ApprovalFuture<'a, Value> {
        Box::pin(async move {
            let index = id.strip_prefix("el_").unwrap().parse::<usize>().unwrap() - 1;
            Ok(self.answers.lock().unwrap()[index].clone())
        })
    }
    fn withdraw<'a>(
        &'a self,
        _: &'a PendingCard,
    ) -> Pin<Box<dyn Future<Output = Withdrawal> + Send + 'a>> {
        Box::pin(async { Withdrawal::Replied })
    }
}
struct Fixture {
    root: tempfile::TempDir,
    sources: Sources,
    cards: Arc<Cards>,
    agent: Arc<AgentKeys>,
    vault: Arc<StrictVault>,
    _lost: tokio::sync::watch::Sender<bool>,
}
fn fixture(agent_keys: Vec<ssh_key::PrivateKey>, enrolled: Vec<(SshTarget, VaultKey)>) -> Fixture {
    let root = scratch();
    super::approval::install_shell_provider();
    let stamp: ScopeStamp = serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"worker","ref":root.path().to_str().unwrap(),"scope_epoch":7,"owner_authorized":true})).unwrap();
    crate::local_secret::authorization::isolate_from_runtime_end(&stamp);
    let context = Context {
        stamp: stamp.clone(),
        project_root: root.path().to_owned(),
        session: "ssh-test".into(),
        task_id: Some("bash-ssh".into()),
        approval_waits: None,
        argv: vec!["git".into(), "push".into()],
        workdir: root.path().display().to_string(),
        purpose: "must not appear on ssh cards".into(),
    };
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&root.path().join("aft.db")).unwrap(),
    ));
    let vault = Arc::new(StrictVault::default());
    let cards = Arc::new(Cards {
        requests: Mutex::new(Vec::new()),
        answers: Mutex::new(Vec::new()),
        choice: Mutex::new("once".into()),
        passphrase: Mutex::new(b"correct passphrase".to_vec()),
        action: Mutex::new(None),
        vault: vault.clone(),
    });
    let agent = Arc::new(AgentKeys(agent_keys, AtomicUsize::new(0)));
    let (lost, receiver) = tokio::sync::watch::channel(false);
    let sources = Sources::new(
        context,
        &stamp,
        db,
        cards.clone(),
        vault.clone(),
        agent.clone(),
        Arc::new(Enrolled(enrolled)),
        receiver,
        Arc::new(|_| {}),
    )
    .unwrap();
    Fixture {
        root,
        sources,
        cards,
        agent,
        vault,
        _lost: lost,
    }
}
async fn sign(sources: &Sources, login: &Login, key: &[u8]) -> Result<Vec<u8>> {
    let data = payload(login, key);
    let mut output = Vec::new();
    sources
        .sign(login, key, &data, 0, &mut |signature| {
            output.extend_from_slice(signature);
            Ok(())
        })
        .await?;
    assert!(super::known_hosts::verify_signature(key, &data, &output));
    Ok(output)
}

#[tokio::test]
async fn lists_agent_vault_and_only_encrypted_openssh_files_with_source_precedence() {
    let a = key();
    let b = key();
    let c = key();
    let a_public = public(&a);
    let b_public = public(&b);
    let c_public = public(&c);
    let target = login(Path::new("/"), "host.test").target;
    let mut f = fixture(
        vec![a],
        vec![
            (
                target.clone(),
                VaultKey {
                    identity: Identity {
                        public_key: a_public.clone(),
                        comment: "duplicate".into(),
                    },
                    credential_id: "signing:duplicate".into(),
                },
            ),
            (
                target,
                VaultKey {
                    identity: Identity {
                        public_key: c_public.clone(),
                        comment: "vault".into(),
                    },
                    credential_id: "signing:enrolled".into(),
                },
            ),
        ],
    );
    let mut login = login(f.root.path(), "host.test");
    let path = f.root.path().join("encrypted");
    encrypted(&path, &b);
    let plain = f.root.path().join("plain");
    std::fs::write(
        &plain,
        b.to_openssh(ssh_key::LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let pem = f.root.path().join("pem");
    std::fs::write(
        &pem,
        b"-----BEGIN RSA PRIVATE KEY-----\nignored\n-----END RSA PRIVATE KEY-----",
    )
    .unwrap();
    let duplicate = f.root.path().join("agent-duplicate");
    encrypted(&duplicate, &f.agent.0[0]);
    login.identity_files = vec![
        path,
        plain,
        pem,
        duplicate,
        f.root.path().join("missing"),
        f.root.path().to_owned(),
    ];
    assert_eq!(
        f.sources
            .identities(&login)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.public_key)
            .collect::<Vec<_>>(),
        vec![a_public.clone(), c_public, b_public]
    );
    assert!(f.cards.requests.lock().unwrap().is_empty());
    sign(&f.sources, &login, &a_public).await.unwrap();
    assert_eq!(f.agent.1.load(Ordering::SeqCst), 1);
    assert_eq!(f.cards.requests.lock().unwrap()[0]["kind"], "consent");
    // Keep the private key out of any formatted assertion output.
    f.sources.clear_listings_for_test();
}

#[tokio::test]
async fn encrypted_file_cards_name_the_file_and_every_signature_needs_new_input() {
    let f = fixture(Vec::new(), Vec::new());
    let private = key();
    let public = public(&private);
    let mut login = login(f.root.path(), "host.test");
    let path = f.root.path().join("id_ed25519");
    encrypted(&path, &private);
    login.identity_files.push(path.clone());
    f.sources.identities(&login).await.unwrap();
    for _ in 0..2 {
        sign(&f.sources, &login, &public).await.unwrap();
    }
    let cards = f.cards.requests.lock().unwrap();
    assert_eq!(cards.len(), 2);
    // The card is checked as serialized JSON, where a Windows path's
    // backslashes are escaped; escape the expected line the same way. The card
    // also writes a Windows path with backslashes only, and the test's folder
    // can come with slashes.
    let shown = if cfg!(windows) {
        path.display().to_string().replace('/', "\\")
    } else {
        path.display().to_string()
    };
    let passphrase_line =
        serde_json::to_string(&format!("Password of the SSH key {shown}")).unwrap();
    let passphrase_line = passphrase_line.trim_matches('"');
    for card in cards.iter() {
        let text = card.to_string();
        assert!(text.contains(passphrase_line));
        assert!(text.contains("sealed_text"));
        assert!(text.contains("The Agent Foundational Toolkit gets the password and unlocks the SSH key with it. Neither the Fonso nor the SSH program ever sees it."));
        assert!(
            text.contains("After logging in, the Fonso can run any command on host.test as alice.")
        );
        assert!(card["facts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|fact| fact["label"] == "Command"
                && fact["value"] == "/usr/bin/ssh -o BatchMode=yes alice@host.test 'a b'"));
        assert!(!text.contains("The Fonso says"));
    }
}

#[tokio::test]
async fn wrong_passphrase_and_replacement_after_listing_deliver_nothing() {
    for replacement in [false, true] {
        let f = fixture(Vec::new(), Vec::new());
        let private = key();
        let public = public(&private);
        let mut login = login(f.root.path(), "host.test");
        let path = f.root.path().join("key");
        encrypted(&path, &private);
        login.identity_files.push(path.clone());
        f.sources.identities(&login).await.unwrap();
        if replacement {
            let other = f.root.path().join("replacement");
            encrypted(&other, &private);
            *f.cards.action.lock().unwrap() =
                Some(Box::new(move || std::fs::rename(other, path).unwrap()));
        } else {
            *f.cards.passphrase.lock().unwrap() = b"wrong passphrase".to_vec();
        }
        let mut signed = false;
        let result = f
            .sources
            .sign(&login, &public, &payload(&login, &public), 0, &mut |_| {
                signed = true;
                Ok(())
            })
            .await;
        assert_eq!(
            result.unwrap_err().render(),
            if replacement {
                "AFT could not sign with the key file, so nothing was sent."
            } else {
                "The key file could not be unlocked, so nothing was sent; the passphrase may be wrong."
            }
        );
        assert!(!signed);
        assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
    }
}

/// Signs once with an encrypted key file, handing the signature to `deliver`.
/// Returns AFT's log lines.
fn file_key_log(
    passphrase: &[u8],
    mut deliver: impl FnMut() -> Result<()> + Send,
) -> (Result<()>, Vec<String>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (result, lines) = crate::logging::capture_log_lines(|| {
        runtime.block_on(async {
            let f = fixture(Vec::new(), Vec::new());
            let private = key();
            let public = public(&private);
            let mut login = login(f.root.path(), "host.test");
            let path = f.root.path().join("id_ed25519");
            encrypted(&path, &private);
            login.identity_files.push(path);
            *f.cards.passphrase.lock().unwrap() = passphrase.to_vec();
            f.sources.identities(&login).await.unwrap();
            let data = payload(&login, &public);
            f.sources
                .sign(&login, &public, &data, 0, &mut |_| deliver())
                .await
        })
    });
    for line in &lines {
        for secret in ["passphrase", "id_ed25519", "host.test", "alice"] {
            assert!(!line.contains(secret), "{line}");
        }
    }
    let cards = lines
        .into_iter()
        .filter(|line| line.contains("approval card"))
        .collect();
    (result, cards)
}

#[test]
fn a_typed_passphrase_stays_in_the_card_log_until_ssh_has_its_signature() {
    let correct = b"correct passphrase".as_slice();
    let unverified = Refusal::SecretCallerUnverified {
        program: Program::Ssh,
    };
    let not_handed_over = Refusal::nothing(Program::Ssh, NothingGiven::HandoffFailed);
    assert_eq!(file_key_log(correct, || Ok(())), (Ok(()), Vec::new()));
    for (passphrase, delivery, refusal, reason) in [
        (
            b"wrong passphrase".as_slice(),
            Ok(()),
            Refusal::nothing(Program::Ssh, NothingGiven::KeyFileLocked),
            "source_failed",
        ),
        (correct, Err(unverified), unverified, "process_unverified"),
        (
            correct,
            Err(not_handed_over),
            not_handed_over,
            "handoff_failed",
        ),
    ] {
        let (result, cards) = file_key_log(passphrase, || delivery);
        assert_eq!(result, Err(refusal), "{reason}: {cards:?}");
        assert_eq!(
            cards,
            [format!(
                "INFO approval card gave nothing: reason={reason} code={} kind=ssh request_id=el_1 task_id=bash-ssh",
                refusal.code()
            )]
        );
    }
}

#[tokio::test]
async fn agent_hour_rule_covers_another_ssh_not_another_target_or_key() {
    let a = key();
    let b = key();
    let a_public = public(&a);
    let b_public = public(&b);
    let f = fixture(vec![a, b], Vec::new());
    *f.cards.choice.lock().unwrap() = "hour".into();
    let first = login(f.root.path(), "host.test");
    f.sources.identities(&first).await.unwrap();
    sign(&f.sources, &first, &a_public).await.unwrap();
    let mut second = first.clone();
    second.argv.push("uptime".into());
    f.sources.identities(&second).await.unwrap();
    sign(&f.sources, &second, &a_public).await.unwrap();
    assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
    sign(&f.sources, &second, &b_public).await.unwrap();
    let other = login(f.root.path(), "other.test");
    f.sources.identities(&other).await.unwrap();
    sign(&f.sources, &other, &a_public).await.unwrap();
    let cards = f.cards.requests.lock().unwrap();
    assert_eq!(cards.len(), 3);
    let text = cards[0].to_string();
    assert!(cards[0]["facts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|fact| fact["label"] == "Command"
            && fact["value"] == "/usr/bin/ssh -o BatchMode=yes alice@host.test 'a b'"));
    assert!(text.contains("After logging in, the Fonso can run any command on host.test as alice."));
    assert!(!text.contains("The Fonso says"));
}

#[tokio::test]
async fn vault_key_uses_only_credential_id_and_its_own_connecting_command() {
    let private = key();
    let public = public(&private);
    let target = login(Path::new("/"), "vault.test").target;
    let f = fixture(
        Vec::new(),
        vec![(
            target.clone(),
            VaultKey {
                identity: Identity {
                    public_key: public.clone(),
                    comment: "enrolled".into(),
                },
                credential_id: "signing:enrolled".into(),
            },
        )],
    );
    let login = login(f.root.path(), "vault.test");
    let signature = sign_private(&private, &payload(&login, &public), 0).unwrap();
    f.vault
        .deposit(Record::Ssh {
            target,
            credential_id: "signing:enrolled".into(),
            signature: Material::new(signature),
        })
        .unwrap();
    f.sources.identities(&login).await.unwrap();
    sign(&f.sources, &login, &public).await.unwrap();
    let cards = f.cards.requests.lock().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["kind"], "secret_use");
    assert!(cards[0].get("description").is_none());
    assert!(!cards[0].to_string().contains("Command:"));
}

#[tokio::test]
async fn shared_revocation_fence_rejects_approval_races_and_oversized_commands() {
    let private = key();
    let public = public(&private);
    let f = fixture(vec![private], Vec::new());
    let mut login = login(f.root.path(), "host.test");
    f.sources.identities(&login).await.unwrap();
    login.argv.push("x".repeat(2049));
    f.sources.identities(&login).await.unwrap();
    assert_eq!(
        sign(&f.sources, &login, &public).await,
        Err(Refusal::SecretCommandTooLong)
    );
    assert!(f.cards.requests.lock().unwrap().is_empty());
    login.argv.pop();
    let stamp = f.sources.authorization_stamp_for_test().clone();
    *f.cards.action.lock().unwrap() = Some(Box::new(move || super::authorization::revoke(&stamp)));
    assert_eq!(
        sign(&f.sources, &login, &public).await,
        Err(Refusal::nothing(Program::Ssh, NothingGiven::AskerEnded))
    );
    assert_eq!(f.agent.1.load(Ordering::SeqCst), 0);
}

#[test]
fn file_signer_uses_requested_rsa_sha2_hash_and_supported_ecdsa_curves() {
    use ssh_key::{Algorithm, EcdsaCurve};
    let algorithms = [
        Algorithm::Rsa { hash: None },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP384,
        },
    ];
    for algorithm in algorithms {
        let private =
            ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, algorithm.clone()).unwrap();
        let public = public(&private);
        for flags in [2, 4] {
            let signature = sign_private(&private, b"userauth signature preimage", flags)
                .unwrap_or_else(|error| panic!("{algorithm:?}, flags={flags}: {error:?}"));
            assert!(super::known_hosts::verify_signature(
                &public,
                b"userauth signature preimage",
                &signature
            ));
            if matches!(algorithm, Algorithm::Rsa { .. }) {
                assert_eq!(
                    Reader::new(&signature).string(),
                    Some(if flags == 2 {
                        b"rsa-sha2-256".as_slice()
                    } else {
                        b"rsa-sha2-512".as_slice()
                    })
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct SigningVault {
    strict: Arc<StrictVault>,
    private: ssh_key::PrivateKey,
    host_key: Vec<u8>,
    requests: Mutex<Vec<Value>>,
    methods: Mutex<Vec<Vec<u8>>>,
}
#[cfg(target_os = "linux")]
impl SecretUseTransport for SigningVault {
    fn secret_use(&self, _: Value) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        Err("the SSH proof accepts only local-use signing requests".into())
    }
    fn secret_local_use(
        &self,
        request: &super::statement::Request,
    ) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        let params = request.to_params();
        self.requests.lock().unwrap().push(params.clone());
        let raw = self.strict.secret_local_use(request)?;
        let mut answer: Value = serde_json::from_slice(&raw).unwrap();
        if answer["result"]["status"] == "signed" {
            let data = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(params["data"].as_str().unwrap())
                .unwrap();
            let mut reader = Reader::new(&data);
            assert!(!reader.string().unwrap().is_empty());
            assert_eq!(reader.byte(), Some(50));
            assert_eq!(
                reader.string(),
                Some(params["target"]["user"].as_str().unwrap().as_bytes())
            );
            assert_eq!(reader.string(), Some(b"ssh-connection".as_slice()));
            let method = reader.string().unwrap();
            assert!(matches!(
                method,
                b"publickey" | b"publickey-hostbound-v00@openssh.com"
            ));
            self.methods.lock().unwrap().push(method.to_vec());
            assert_eq!(reader.byte(), Some(1));
            assert_eq!(reader.string(), Some(b"ssh-ed25519".as_slice()));
            assert_eq!(reader.string(), Some(public(&self.private).as_slice()));
            if method == b"publickey-hostbound-v00@openssh.com" {
                assert_eq!(reader.string(), Some(self.host_key.as_slice()));
            }
            assert!(reader.done());
            answer["result"]["signature_b64url"] =
                json!(base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(sign_private(&self.private, &data, 0).unwrap()));
        }
        Ok(Zeroizing::new(serde_json::to_vec(&answer).unwrap()))
    }
}

/// A real OpenSSH client binds to a real sshd; only the enrolled fake vault
/// holds the login key. Motor proves authentication despite its nologin
/// account; a marked disposable VM also proves shell, git and scp sessions.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "only scripts/local-secret-sshd-proof.sh in Motor or a marked disposable Linux VM"]
fn vault_signed_sshd_login_and_nested_ssh_targets() {
    use super::caller::{CallSession, ProcessIdentity};
    use aft_engine::local_secret::helper::{Handler, Listener};
    use aft_engine::local_secret::ssh_agent::{Agent, CallPolicy, VersionCache};
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    let full_session = std::env::var_os("AFT_SSH_FULL_SESSION_PROOF").is_some();
    let motor =
        std::env::var_os("MOTOR_CALLER_WORKSPACE").is_some() && Path::new("/run/motor").is_dir();
    assert!(if full_session {
        !motor && Path::new("/etc/aft-disposable-vm").is_file()
    } else {
        motor
    });
    let sshd = std::env::var_os("AFT_PROOF_SSHD").expect("guarded script supplies sshd");
    let root = scratch();
    let root = root.path().canonicalize().unwrap();
    let username = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    let private = key();
    let public = public(&private);
    std::fs::write(
        root.join("authorized_keys"),
        private.public_key().to_openssh().unwrap(),
    )
    .unwrap();
    assert!(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(root.join("host_key"))
        .status()
        .unwrap()
        .success());
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let config = root.join("sshd_config");
    std::fs::write(&config, format!("ListenAddress 127.0.0.1\nPort {port}\nHostKey {}\nAuthorizedKeysFile {}\nPidFile {}\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitRootLogin prohibit-password\nLogLevel VERBOSE\n", root.join("host_key").display(), root.join("authorized_keys").display(), root.join("sshd.pid").display())).unwrap();
    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Running(
        Command::new(sshd)
            .args(["-D", "-f"])
            .arg(config)
            .arg("-E")
            .arg(root.join("sshd.log"))
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "sshd exited: {}",
            std::fs::read_to_string(root.join("sshd.log")).unwrap_or_default()
        );
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "sshd startup deadline"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let host = ssh_key::PublicKey::from_openssh(
        &std::fs::read_to_string(root.join("host_key.pub")).unwrap(),
    )
    .unwrap();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(
        home.join(".ssh/known_hosts"),
        format!(
            "[localhost]:{port},[127.0.0.1]:{port} {}\n",
            host.to_openssh().unwrap()
        ),
    )
    .unwrap();
    let client = root.join("ssh_config");
    std::fs::write(&client, format!("Host *\n User {username}\n Port {port}\n BatchMode yes\n StrictHostKeyChecking yes\n UserKnownHostsFile {}\n IdentityFile none\n PasswordAuthentication no\n KbdInteractiveAuthentication no\n", home.join(".ssh/known_hosts").display())).unwrap();
    let remotes = root.join("remote.git");
    assert!(Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(&remotes)
        .status()
        .unwrap()
        .success());
    let local = root.join("repo");
    assert!(Command::new("git")
        .args(["init", "-q"])
        .arg(&local)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(&local)
        .args([
            "-c",
            "user.name=Proof",
            "-c",
            "user.email=proof@example.test",
            "commit",
            "--allow-empty",
            "-qm",
            "proof"
        ])
        .status()
        .unwrap()
        .success());
    let file = root.join("copy-source");
    std::fs::write(&file, "scp proof").unwrap();
    let ssh_command = format!("/usr/bin/ssh -F {}", client.display());
    // A nested shell connects to each known-host name without starting a
    // new OS session, so both SSH clients remain inside the agent's call.
    let script = if full_session {
        format!("read ready\n/usr/bin/ssh -F {} localhost printf login-ok && GIT_SSH_COMMAND='{}' git -C {} push 'ssh://localhost{}' HEAD:refs/heads/proof && GIT_SSH_COMMAND='{}' git clone -q 'ssh://localhost{}' {} && scp -O -F {} {} '127.0.0.1:{}' && scp -O -F {} '127.0.0.1:{}' {} && /bin/sh -c '/usr/bin/ssh -F {} localhost true && /usr/bin/ssh -F {} 127.0.0.1 true' && /usr/bin/ssh -F {} -o PubkeyAuthentication=unbound localhost printf classic-ok", client.display(), ssh_command, local.display(), remotes.display(), ssh_command, remotes.display(), root.join("clone").display(), client.display(), file.display(), root.join("copy-destination").display(), client.display(), root.join("copy-destination").display(), root.join("copy-returned").display(), client.display(), client.display(), client.display())
    } else {
        // The job account's nologin shell may reject a session after public
        // key authentication. Run both clients and check sshd's auth log.
        format!("read ready\n/usr/bin/ssh -F {} localhost printf login-ok\n/usr/bin/ssh -F {} -o PubkeyAuthentication=unbound localhost printf classic-ok\nexit 0", client.display(), client.display())
    };

    let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
    let handler: Handler = {
        let slot = slot.clone();
        Arc::new(move |connection| slot.lock().unwrap().as_ref().unwrap().handler()(connection))
    };
    // The worktree's absolute name may exceed sockaddr_un's path limit.
    // This short alias names an open directory inside the same scratch tree.
    use std::os::fd::AsRawFd;
    let socket_directory = File::open(&root).unwrap();
    let socket_parent = PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        socket_directory.as_raw_fd()
    ));
    let listener = Listener::bind(
        &socket_parent,
        Program::Ssh,
        Arc::new(|_, _| Ok(())),
        handler,
    )
    .unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &script])
        .env("SSH_AUTH_SOCK", listener.endpoint())
        .env_remove("SSH_ASKPASS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid is async-signal-safe and does not touch parent memory.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = Running(command.spawn().unwrap());
    let leader = ProcessIdentity::of_pid(child.0.id(), Program::Ssh).unwrap();
    let session = CallSession::new(leader, unsafe { libc::getuid() }, Program::Ssh).unwrap();
    let mut f = fixture(Vec::new(), Vec::new());
    let targets: Vec<_> = ["localhost", "127.0.0.1"]
        .into_iter()
        .map(|host| SshTarget {
            user: username.clone(),
            host: host.into(),
            port,
        })
        .collect();
    f.sources.replace_enrolled_for_test(Arc::new(Enrolled(
        targets
            .iter()
            .map(|t| {
                (
                    t.clone(),
                    VaultKey {
                        identity: Identity {
                            public_key: public.clone(),
                            comment: "vault proof".into(),
                        },
                        credential_id: "signing:proof".into(),
                    },
                )
            })
            .collect(),
    )));
    for target in &targets {
        f.vault
            .deposit(Record::Ssh {
                target: target.clone(),
                credential_id: "signing:proof".into(),
                signature: Material::new(vec![1]),
            })
            .unwrap();
    }
    let vault = Arc::new(SigningVault {
        strict: f.vault.clone(),
        private,
        host_key: host.to_bytes().unwrap(),
        requests: Mutex::new(Vec::new()),
        methods: Mutex::new(Vec::new()),
    });
    f.sources.replace_vault_for_test(vault.clone());
    let refusals = Arc::new(Mutex::new(Vec::new()));
    let errors = refusals.clone();
    f.sources
        .replace_refusals_for_test(Arc::new(move |refusal| {
            errors.lock().unwrap().push(format!("{refusal:?}"))
        }));
    let ssh = super::trusted_binary::verify_path(
        Path::new("/usr/bin/ssh"),
        unsafe { libc::getuid() },
        &[],
        Program::Ssh,
    )
    .unwrap();
    let plan = crate::sandbox_spawn::SpawnPlan::Unsandboxed;
    *slot.lock().unwrap() = Some(Agent::new(
        CallPolicy {
            session: session.clone(),
            ssh: Some(ssh),
            // The shell still waits for its go, as before a real call starts.
            known_hosts: Arc::new(super::known_hosts::KnownHosts::read(&home, &plan)),
            plan,
            environment: std::env::vars().collect::<HashMap<_, _>>(),
            home,
            starter: None,
            invoking_uid: unsafe { libc::getuid() },
        },
        Arc::new(f.sources),
        Arc::new(VersionCache::default()),
    ));
    listener.arm(session).unwrap();
    child.0.stdin.take().unwrap().write_all(b"go\n").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "ssh proof deadline; refusals: {:?}",
            refusals.lock().unwrap()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut stdout = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        status.success(),
        "ssh failed: {stdout} {stderr}; refusals: {:?}; server: {}",
        refusals.lock().unwrap(),
        std::fs::read_to_string(root.join("sshd.log")).unwrap()
    );
    let server_log = std::fs::read_to_string(root.join("sshd.log")).unwrap();
    assert!(
        server_log
            .matches(&format!("Accepted publickey for {username} "))
            .count()
            >= 2,
        "both clients must authenticate: {server_log}"
    );
    if full_session {
        assert_eq!(stdout, "login-okclassic-ok");
        assert_eq!(
            std::fs::read_to_string(root.join("copy-destination")).unwrap(),
            "scp proof"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("copy-returned")).unwrap(),
            "scp proof"
        );
        let original = Command::new("git")
            .arg("-C")
            .arg(&local)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let cloned = Command::new("git")
            .arg("-C")
            .arg(root.join("clone"))
            .args(["rev-parse", "refs/remotes/origin/proof"])
            .output()
            .unwrap();
        assert!(original.status.success() && cloned.status.success());
        assert_eq!(original.stdout, cloned.stdout);
    }
    assert!(refusals.lock().unwrap().is_empty());
    let requests = vault.requests.lock().unwrap();
    assert!(requests
        .iter()
        .all(|r| r["key"] == "signing:proof" && r.get("purpose").is_none()));
    if full_session {
        for command in ["git-receive-pack", "git-upload-pack", "scp -t", "scp -f"] {
            assert!(requests
                .iter()
                .any(|r| r["command"].as_str().unwrap().contains(command)));
        }
        for target in &targets {
            assert!(requests.iter().any(|r| r["target"]["host"] == target.host));
        }
    }
    assert_eq!(
        f.cards.requests.lock().unwrap().len(),
        if full_session { 2 } else { 1 },
        "one hour grant for each distinct target"
    );
    let methods = vault.methods.lock().unwrap();
    assert!(methods
        .iter()
        .any(|m| m == b"publickey-hostbound-v00@openssh.com"));
    assert!(methods.iter().any(|m| m == b"publickey"));
    if full_session {
        println!("vault ssh session proof: hostbound and classic logins, git clone/push, scp both ways, and two-ssh script passed");
    } else {
        assert_eq!(methods.len(), 2);
        println!("vault ssh native auth proof: hostbound and classic authentication accepted by real sshd; real bind, signature verification and caller checks passed (Motor's nologin account does not run shell sessions)");
    }
}
