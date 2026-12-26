//! Key provenance and one-signature custody behind the verified SSH agent.
//! Vault key listings are supplied by an injected `EnrolledKeys` implementation.

use super::approval::{self, ApprovalFuture, Broker, Consent, Context, SshKey, SshSigner};
use super::cards::CardDb;
use super::known_hosts::{put_string, Reader};
use super::refusal::{NothingGiven, Program, Refusal};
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
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn clear_listings_for_test(&mut self) {
        self.listings.get_mut().unwrap().clear();
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn authorization_stamp_for_test(&self) -> &ScopeStamp {
        &self.context.stamp
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn replace_enrolled_for_test(&mut self, keys: Arc<dyn EnrolledKeys>) {
        self.enrolled = keys;
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn replace_vault_for_test(&mut self, vault: Arc<dyn SecretUseTransport>) {
        self.vault = vault;
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn replace_refusals_for_test(&mut self, sink: RefusalSink) {
        self.refusals = sink;
    }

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
        let authorization = super::authorization::for_call(&context.stamp, lifetime)
            .ok_or(Refusal::nothing(Program::Ssh, NothingGiven::AskerEnded))?;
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
            let log = approved.card_log();
            approved
                .deliver(|signature| deliver(signature.expose()))
                .await?
                .map_err(|error| log.refuse(error))?;
            log.delivered();
            Ok(())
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
                .ok_or(Refusal::nothing(
                    Program::Ssh,
                    NothingGiven::KeyFileUnsigned,
                ))?;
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
        let unsigned = Refusal::nothing(Program::Ssh, NothingGiven::KeyFileUnsigned);
        let (identity, bytes) = Self::read(&self.path).map_err(|_| unsigned)?;
        if identity != self.identity
            || <[u8; 32]>::from(Sha256::digest(&bytes)) != self.digest
            || encrypted_header(&bytes).as_deref() != Some(public_key)
        {
            return Err(unsigned);
        }
        let encrypted = ssh_key::PrivateKey::from_openssh(&bytes).map_err(|_| unsigned)?;
        let private = encrypted
            .decrypt(passphrase.expose())
            .map_err(|_| Refusal::nothing(Program::Ssh, NothingGiven::KeyFileLocked))?;
        let signature = sign_private(&private, data, flags).map_err(|_| unsigned)?;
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

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn sign_private_for_test(
    private: &ssh_key::PrivateKey,
    data: &[u8],
    flags: u32,
) -> Result<Vec<u8>> {
    sign_private(private, data, flags)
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
