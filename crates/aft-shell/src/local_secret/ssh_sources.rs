//! Key provenance and one-signature custody behind the verified SSH agent.
//! Vault key listings are supplied by an injected `EnrolledKeys` implementation.

use super::approval::{self, ApprovalFuture, Broker, Consent, Context, SshKey, SshSigner};
use super::cards::CardDb;
use super::known_hosts::{put_string, Reader};
use super::refusal::{Program, Refusal};
use super::ssh_agent::{Backend, BackendFuture, Delivery, Identity, Login};
use super::statement::SshTarget;
use super::trusted_binary::FileIdentity;
use crate::secret::vault::{Material, SecretUseTransport};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use subc_protocol::scope::ScopeStamp;
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, Refusal<'static>>;

/// The user's configured upstream socket, never a socket selected by tool input.
pub trait UserAgent: Send + Sync {
    fn identities(&self) -> BackendFuture<'_, Vec<Identity>>;
    fn sign<'a>(&'a self, key: &'a [u8], data: &'a [u8], flags: u32)
        -> BackendFuture<'a, Material>;
}

#[derive(Clone)]
pub struct VaultKey {
    pub identity: Identity,
    pub credential_id: String,
}

/// Implementations list only keys enrolled for this exact target. Signing uses
/// the shared statement codec, not this adapter, and names only credential_id.
pub trait EnrolledKeys: Send + Sync {
    fn identities<'a>(&'a self, target: &'a SshTarget) -> BackendFuture<'a, Vec<VaultKey>>;
}

pub struct UnavailableEnrolledKeys;
impl EnrolledKeys for UnavailableEnrolledKeys {
    fn identities<'a>(&'a self, _: &'a SshTarget) -> BackendFuture<'a, Vec<VaultKey>> {
        static NOTICE: Once = Once::new();
        NOTICE.call_once(|| {
            log::warn!(
                "Vault ssh keys unavailable: CKCRED enrollment listing samples are not published"
            )
        });
        Box::pin(async { Ok(Vec::new()) })
    }
}

pub type RefusalSink = Arc<dyn for<'a> Fn(Refusal<'a>) + Send + Sync>;

/// Dependencies belong to the call, while argv and cwd belong to each connecting
/// ssh. The authorization fence is obtained from the shared revocation registry.
pub struct Sources {
    context: Context,
    authorization: Arc<approval::Authorization>,
    db: CardDb,
    consent: Arc<dyn Consent>,
    vault: Arc<dyn SecretUseTransport>,
    user_agent: Arc<dyn UserAgent>,
    enrolled: Arc<dyn EnrolledKeys>,
    lost: tokio::sync::watch::Receiver<bool>,
    refusals: RefusalSink,
    listings: Mutex<Vec<Listing>>,
}

struct Listing {
    target: SshTarget,
    argv: Vec<String>,
    cwd: PathBuf,
    keys: Vec<ListedKey>,
}
#[derive(Clone)]
struct ListedKey {
    identity: Identity,
    source: Source,
}
#[derive(Clone)]
enum Source {
    Agent,
    Vault(String),
    File(KeyFile),
}

impl Sources {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        context: Context,
        lifetime: &ScopeStamp,
        db: CardDb,
        consent: Arc<dyn Consent>,
        vault: Arc<dyn SecretUseTransport>,
        user_agent: Arc<dyn UserAgent>,
        enrolled: Arc<dyn EnrolledKeys>,
        lost: tokio::sync::watch::Receiver<bool>,
        refusals: RefusalSink,
    ) -> Result<Self> {
        let authorization = super::authorization::for_call(&context.stamp, lifetime).ok_or(
            Refusal::SecretNotApproved {
                program: Program::Ssh,
            },
        )?;
        Ok(Self {
            context,
            authorization,
            db,
            consent,
            vault,
            user_agent,
            enrolled,
            lost,
            refusals,
            listings: Mutex::new(Vec::new()),
        })
    }

    fn broker(&self, login: &Login, signer: RequestSigner) -> Result<Broker> {
        let mut context = self.context.clone();
        context.argv = login.argv.clone();
        context.workdir = login
            .cwd
            .to_str()
            .ok_or(Refusal::SecretNotDelivered)?
            .to_owned();
        // SSH has no agent-authored purpose, even when its parent tool call does.
        context.purpose.clear();
        Ok(Broker::new(
            context,
            self.db.clone(),
            self.authorization.clone(),
            self.consent.clone(),
            self.vault.clone(),
            Arc::new(signer),
            Arc::new(NoCredentialHelper),
            self.lost.clone(),
        ))
    }
}

impl Listing {
    fn matches(&self, login: &Login) -> bool {
        self.target == login.target && self.argv == login.argv && self.cwd == login.cwd
    }
}

impl Backend for Sources {
    fn identities<'a>(&'a self, login: &'a Login) -> BackendFuture<'a, Vec<Identity>> {
        Box::pin(async move {
            if let Some(listing) = self
                .listings
                .lock()
                .map_err(|_| Refusal::SecretNotDelivered)?
                .iter()
                .find(|listing| listing.matches(login))
            {
                return Ok(listing
                    .keys
                    .iter()
                    .map(|key| key.identity.clone())
                    .collect());
            }
            // An absent or stale upstream agent must not hide vault/file keys.
            let mut keys: Vec<_> = self
                .user_agent
                .identities()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|identity| ListedKey {
                    identity,
                    source: Source::Agent,
                })
                .collect();
            for key in self.enrolled.identities(&login.target).await? {
                if !keys
                    .iter()
                    .any(|k| k.identity.public_key == key.identity.public_key)
                {
                    keys.push(ListedKey {
                        identity: key.identity,
                        source: Source::Vault(key.credential_id),
                    });
                }
            }
            for path in &login.identity_files {
                if let Ok((file, public_key)) = KeyFile::list(path) {
                    if !keys.iter().any(|k| k.identity.public_key == public_key) {
                        keys.push(ListedKey {
                            identity: Identity {
                                public_key,
                                comment: path.display().to_string(),
                            },
                            source: Source::File(file),
                        });
                    }
                }
            }
            let identities = keys.iter().map(|key| key.identity.clone()).collect();
            let mut listings = self
                .listings
                .lock()
                .map_err(|_| Refusal::SecretNotDelivered)?;
            // Preserve the first file identity: a concurrent list must not bless
            // a replacement while an earlier connection has an approval open.
            if let Some(listing) = listings.iter().find(|listing| listing.matches(login)) {
                return Ok(listing
                    .keys
                    .iter()
                    .map(|key| key.identity.clone())
                    .collect());
            } else {
                listings.push(Listing {
                    target: login.target.clone(),
                    argv: login.argv.clone(),
                    cwd: login.cwd.clone(),
                    keys,
                });
            }
            Ok(identities)
        })
    }

    fn sign<'a>(
        &'a self,
        login: &'a Login,
        key: &'a [u8],
        data: &'a [u8],
        flags: u32,
        deliver: &'a mut Delivery<'_>,
    ) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let source = self
                .listings
                .lock()
                .map_err(|_| Refusal::SecretNotDelivered)?
                .iter()
                .find(|listing| listing.matches(login))
                .and_then(|listing| listing.keys.iter().find(|k| k.identity.public_key == key))
                .map(|key| key.source.clone())
                .ok_or(Refusal::SecretNotDelivered)?;
            let (source, file) = match source {
                Source::Agent => (SshKey::Agent, None),
                Source::Vault(credential_id) => (SshKey::Vault { credential_id }, None),
                Source::File(file) => (
                    SshKey::EncryptedFile {
                        path: file
                            .path
                            .to_str()
                            .ok_or(Refusal::SecretNotDelivered)?
                            .to_owned(),
                    },
                    Some(file),
                ),
            };
            let broker = self.broker(
                login,
                RequestSigner {
                    agent: self.user_agent.clone(),
                    file,
                    flags,
                },
            )?;
            let approved = broker
                .ssh_sign(approval::SshSignRequest {
                    source,
                    public_key: key.to_vec(),
                    data: data.to_vec(),
                    target: login.target.clone(),
                })
                .await?;
            approved
                .deliver(|signature| deliver(signature.expose()))
                .await?
        })
    }

    fn refused(&self, refusal: Refusal<'_>) {
        (self.refusals)(refusal);
    }
}

struct NoCredentialHelper;
impl approval::CredentialHelper for NoCredentialHelper {
    fn configured(&self) -> bool {
        false
    }
    fn fill<'a>(
        &'a self,
        _: &'a super::statement::ProxyTarget,
        _: &'a str,
    ) -> ApprovalFuture<'a, Option<approval::Credential>> {
        Box::pin(async { Ok(None) })
    }
}

struct RequestSigner {
    agent: Arc<dyn UserAgent>,
    file: Option<KeyFile>,
    flags: u32,
}
impl SshSigner for RequestSigner {
    fn agent_sign<'a>(&'a self, key: &'a [u8], data: &'a [u8]) -> ApprovalFuture<'a, Material> {
        self.agent.sign(key, data, self.flags)
    }
    fn file_sign<'a>(
        &'a self,
        path: &'a str,
        key: &'a [u8],
        data: &'a [u8],
        passphrase: Material,
    ) -> ApprovalFuture<'a, Material> {
        Box::pin(async move {
            let file = self
                .file
                .as_ref()
                .filter(|f| f.path == Path::new(path))
                .ok_or(Refusal::SecretNotDelivered)?;
            file.sign(key, data, self.flags, passphrase)
        })
    }
}

#[derive(Clone)]
struct KeyFile {
    path: PathBuf,
    identity: FileIdentity,
    digest: [u8; 32],
}

impl KeyFile {
    fn read(path: &Path) -> Result<(FileIdentity, Zeroizing<Vec<u8>>)> {
        if !path.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err(Refusal::SecretNotDelivered);
        }
        let mut options = File::options();
        options.read(true);
        // Opening a FIFO planted after the metadata check must not block AFT.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = options
            .open(path)
            .map_err(|_| Refusal::SecretNotDelivered)?;
        let metadata = file.metadata().map_err(|_| Refusal::SecretNotDelivered)?;
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            return Err(Refusal::SecretNotDelivered);
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        };
        #[cfg(windows)]
        let identity = super::trusted_binary::windows_file_identity(&file)
            .map_err(|_| Refusal::SecretNotDelivered)?;
        let mut bytes = Zeroizing::new(Vec::new());
        let mut chunk = Zeroizing::new([0; 8192]);
        loop {
            let count = file
                .read(chunk.as_mut())
                .map_err(|_| Refusal::SecretNotDelivered)?;
            if count == 0 {
                break;
            }
            if bytes.len() + count > 1024 * 1024 {
                return Err(Refusal::SecretNotDelivered);
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        Ok((identity, bytes))
    }

    fn list(path: &Path) -> Result<(Self, Vec<u8>)> {
        let (identity, bytes) = Self::read(path)?;
        let public_key = encrypted_header(&bytes).ok_or(Refusal::SecretNotDelivered)?;
        Ok((
            Self {
                path: path.to_owned(),
                identity,
                digest: Sha256::digest(&bytes).into(),
            },
            public_key,
        ))
    }

    fn sign(
        &self,
        public_key: &[u8],
        data: &[u8],
        flags: u32,
        passphrase: Material,
    ) -> Result<Material> {
        let (identity, bytes) = Self::read(&self.path)?;
        if identity != self.identity
            || <[u8; 32]>::from(Sha256::digest(&bytes)) != self.digest
            || encrypted_header(&bytes).as_deref() != Some(public_key)
        {
            return Err(Refusal::SecretNotDelivered);
        }
        let encrypted =
            ssh_key::PrivateKey::from_openssh(&bytes).map_err(|_| Refusal::SecretNotDelivered)?;
        let private = encrypted
            .decrypt(passphrase.expose())
            .map_err(|_| Refusal::SecretNotDelivered)?;
        let signature = sign_private(&private, data, flags)?;
        // Both types erase private material on drop, before socket delivery or
        // any later sign request can run. No passphrase/key cache exists.
        drop(private);
        drop(passphrase);
        Ok(Material::new(signature))
    }
}

fn encrypted_header(pem: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(pem).ok()?.trim();
    let body = text
        .strip_prefix("-----BEGIN OPENSSH PRIVATE KEY-----")?
        .strip_suffix("-----END OPENSSH PRIVATE KEY-----")?;
    let encoded = Zeroizing::new(body.split_whitespace().collect::<String>());
    let bytes = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .ok()?,
    );
    let mut reader = Reader::new(bytes.strip_prefix(b"openssh-key-v1\0")?);
    if reader.string()? == b"none" {
        return None;
    }
    reader.string()?; // KDF name
    reader.string()?; // KDF parameters
    if reader.u32()? != 1 {
        return None;
    }
    Some(reader.string()?.to_vec())
}

fn sign_private(private: &ssh_key::PrivateKey, data: &[u8], flags: u32) -> Result<Vec<u8>> {
    use ssh_signature::{SignatureEncoding, Signer};
    let signature: ssh_key::Signature = if let Some(key) = private.key_data().rsa() {
        if !matches!(flags, 2 | 4) {
            return Err(Refusal::SecretNotDelivered);
        }
        // ssh-key 0.6.7's conversion repeats p instead of using q. Construct the
        // components explicitly so RSA validates the actual two-prime key.
        let key = rsa::RsaPrivateKey::from_components(
            rsa::BigUint::from_bytes_be(key.public.n.as_bytes()),
            rsa::BigUint::from_bytes_be(key.public.e.as_bytes()),
            rsa::BigUint::from_bytes_be(key.private.d.as_bytes()),
            vec![
                rsa::BigUint::from_bytes_be(key.private.p.as_bytes()),
                rsa::BigUint::from_bytes_be(key.private.q.as_bytes()),
            ],
        )
        .map_err(|_| Refusal::SecretNotDelivered)?;
        // rsa carries RUSTSEC-2023-0071 (Marvin): private operations are not
        // constant-time. Before every file-key signature the person must enter
        // the passphrase on a new approval card, preventing timing collection
        // at the scale needed to exploit the leak.
        let (hash, bytes) = if flags == 2 {
            (
                ssh_key::HashAlg::Sha256,
                rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(key)
                    .try_sign(data)
                    .map_err(|_| Refusal::SecretNotDelivered)?
                    .to_vec(),
            )
        } else {
            (
                ssh_key::HashAlg::Sha512,
                rsa::pkcs1v15::SigningKey::<sha2::Sha512>::new(key)
                    .try_sign(data)
                    .map_err(|_| Refusal::SecretNotDelivered)?
                    .to_vec(),
            )
        };
        ssh_key::Signature::new(ssh_key::Algorithm::Rsa { hash: Some(hash) }, bytes)
            .map_err(|_| Refusal::SecretNotDelivered)?
    } else {
        private
            .try_sign(data)
            .map_err(|_| Refusal::SecretNotDelivered)?
    };
    Vec::<u8>::try_from(signature).map_err(|_| Refusal::SecretNotDelivered)
}

/// OpenSSH wire adapter for the user's own configured agent. Each operation has
/// a fresh connection and a deadline; only signature bytes can return to SSH.
pub struct SocketAgent(pub Option<PathBuf>);
impl SocketAgent {
    async fn exchange(&self, packet: &[u8]) -> Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let path = self.0.as_ref().ok_or(Refusal::SecretNotDelivered)?;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            #[cfg(unix)]
            let mut stream = tokio::net::UnixStream::connect(path)
                .await
                .map_err(|_| Refusal::SecretNotDelivered)?;
            #[cfg(windows)]
            let mut stream = tokio::net::windows::named_pipe::ClientOptions::new()
                .open(path)
                .map_err(|_| Refusal::SecretNotDelivered)?;
            let mut framed = Vec::new();
            put_string(&mut framed, packet);
            stream
                .write_all(&framed)
                .await
                .map_err(|_| Refusal::SecretNotDelivered)?;
            let length = stream
                .read_u32()
                .await
                .map_err(|_| Refusal::SecretNotDelivered)? as usize;
            if length == 0 || length > 1024 * 1024 {
                return Err(Refusal::SecretNotDelivered);
            }
            let mut response = vec![0; length];
            stream
                .read_exact(&mut response)
                .await
                .map_err(|_| Refusal::SecretNotDelivered)?;
            Ok(response)
        })
        .await
        .map_err(|_| Refusal::SecretNotDelivered)?
    }
}
impl UserAgent for SocketAgent {
    fn identities(&self) -> BackendFuture<'_, Vec<Identity>> {
        Box::pin(async {
            let bytes = self.exchange(&[11]).await?;
            let mut reader = Reader::new(&bytes);
            if reader.byte() != Some(12) {
                return Err(Refusal::SecretNotDelivered);
            }
            let count = reader.u32().ok_or(Refusal::SecretNotDelivered)?;
            let mut identities = Vec::new();
            for _ in 0..count {
                identities.push(Identity {
                    public_key: reader.string().ok_or(Refusal::SecretNotDelivered)?.to_vec(),
                    comment: String::from_utf8_lossy(
                        reader.string().ok_or(Refusal::SecretNotDelivered)?,
                    )
                    .into_owned(),
                });
            }
            if !reader.done() {
                return Err(Refusal::SecretNotDelivered);
            }
            Ok(identities)
        })
    }
    fn sign<'a>(
        &'a self,
        key: &'a [u8],
        data: &'a [u8],
        flags: u32,
    ) -> BackendFuture<'a, Material> {
        Box::pin(async move {
            let mut request = vec![13];
            put_string(&mut request, key);
            put_string(&mut request, data);
            request.extend_from_slice(&flags.to_be_bytes());
            let response = self.exchange(&request).await?;
            let mut reader = Reader::new(&response);
            if reader.byte() != Some(14) {
                return Err(Refusal::SecretNotDelivered);
            }
            let signature = reader.string().ok_or(Refusal::SecretNotDelivered)?.to_vec();
            if !reader.done() {
                return Err(Refusal::SecretNotDelivered);
            }
            Ok(Material::new(signature))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::cards::{PendingCard, Withdrawal};
    use super::super::sealed_text::SealedText;
    use super::super::statement::fake::{Duration, Record, StrictVault};
    use super::*;
    use serde_json::{json, Value};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
    fn encrypted(path: &Path, key: &ssh_key::PrivateKey) {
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
                approval::validate_filed_card(&params).map_err(|_| Refusal::SecretNotDelivered)?;
                let mut requests = self.requests.lock().unwrap();
                let id = format!("el_{}", requests.len() + 1);
                let mut answer = json!({"kind":"consent", "state":"answered", "elicitation_id":id,"round":0,"answer":{"choice_id":self.choice.lock().unwrap().clone()}});
                if let Some(input) = params.get("inputs").and_then(|v| v.get(0)) {
                    use hpke::{aead::ChaCha20Poly1305, kdf::HkdfSha256, kem::X25519HkdfSha256};
                    use hpke::{Deserializable, Serializable};
                    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(input["hpke"]["public_key"].as_str().unwrap())
                        .unwrap();
                    let recipient =
                        <X25519HkdfSha256 as hpke::Kem>::PublicKey::from_bytes(&bytes).unwrap();
                    let info = format!("{{\"card\":\"{id}\",\"field\":\"passphrase\",\"round\":0,\"v\":\"ck-sealed-text/v1\"}}");
                    let (enc, mut sender) =
                        hpke::setup_sender::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256, _>(
                            &hpke::OpModeS::Base,
                            &recipient,
                            info.as_bytes(),
                            &mut rand::rngs::OsRng,
                        )
                        .unwrap();
                    let ciphertext = sender.seal(&self.passphrase.lock().unwrap(), &[]).unwrap();
                    answer["answer"]["choice_id"] = json!("send");
                    answer["answer_inputs"] = json!([{"id":"passphrase", "enc":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(enc.to_bytes()),"ciphertext":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ciphertext)}]);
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
    fn fixture(
        agent_keys: Vec<ssh_key::PrivateKey>,
        enrolled: Vec<(SshTarget, VaultKey)>,
    ) -> Fixture {
        let root = scratch();
        let stamp: ScopeStamp = serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"worker","ref":root.path().to_str().unwrap(),"scope_epoch":7,"owner_authorized":true})).unwrap();
        let context = Context {
            stamp: stamp.clone(),
            project_root: root.path().to_owned(),
            session: "ssh-test".into(),
            argv: vec!["git".into(), "push".into()],
            workdir: root.path().display().to_string(),
            agent: "Test agent".into(),
            purpose: "must not appear on ssh cards".into(),
        };
        let db = Arc::new(Mutex::new(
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
        assert!(super::super::known_hosts::verify_signature(
            key, &data, &output
        ));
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
        f.sources.listings.get_mut().unwrap().clear();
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
        // backslashes are escaped; escape the expected line the same way.
        let passphrase_line =
            serde_json::to_string(&format!("Passphrase for key {}", path.display())).unwrap();
        let passphrase_line = passphrase_line.trim_matches('"');
        for card in cards.iter() {
            let text = card.to_string();
            assert!(text.contains(passphrase_line));
            assert!(text.contains("sealed_text"));
            assert!(text.contains("AFT unlocks the key itself; ssh never sees the passphrase."));
            assert!(text.contains("A login gives the agent a shell on host.test as alice."));
            assert!(card["facts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|fact| fact["label"] == "Command"
                    && fact["value"] == "/usr/bin/ssh -o BatchMode=yes alice@host.test 'a b'"));
            assert!(!text.contains("The agent says"));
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
            assert_eq!(result, Err(Refusal::SecretNotDelivered));
            assert!(!signed);
            assert_eq!(f.cards.requests.lock().unwrap().len(), 1);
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
        assert!(text.contains("A login gives the agent a shell on host.test as alice."));
        assert!(!text.contains("The agent says"));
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
        let stamp = f.sources.context.stamp.clone();
        *f.cards.action.lock().unwrap() = Some(Box::new(move || {
            super::super::authorization::revoke(&stamp)
        }));
        assert_eq!(
            sign(&f.sources, &login, &public).await,
            Err(Refusal::SecretNotApproved {
                program: Program::Ssh
            })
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
                assert!(super::super::known_hosts::verify_signature(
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
            request: &super::super::statement::Request,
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
        use super::super::caller::{CallSession, ProcessIdentity};
        use super::super::helper::{Handler, Listener};
        use super::super::ssh_agent::{Agent, CallPolicy, VersionCache};
        use std::collections::HashMap;
        use std::io::Write;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let full_session = std::env::var_os("AFT_SSH_FULL_SESSION_PROOF").is_some();
        let motor = std::env::var_os("MOTOR_CALLER_WORKSPACE").is_some()
            && Path::new("/run/motor").is_dir();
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
        f.sources.enrolled = Arc::new(Enrolled(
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
        ));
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
        f.sources.vault = vault.clone();
        let refusals = Arc::new(Mutex::new(Vec::new()));
        let errors = refusals.clone();
        f.sources.refusals =
            Arc::new(move |refusal| errors.lock().unwrap().push(format!("{refusal:?}")));
        let ssh = super::super::trusted_binary::verify_path(
            Path::new("/usr/bin/ssh"),
            unsafe { libc::getuid() },
            &[],
            Program::Ssh,
        )
        .unwrap();
        *slot.lock().unwrap() = Some(Agent::new(
            CallPolicy {
                session: session.clone(),
                ssh: Some(ssh),
                plan: crate::sandbox_spawn::SpawnPlan::Unsandboxed,
                environment: std::env::vars().collect::<HashMap<_, _>>(),
                home,
                writable_roots: Vec::new(),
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
}
