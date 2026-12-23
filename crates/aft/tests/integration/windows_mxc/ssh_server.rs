//! A one-connection SSH server for a synthetic host and login. It offers one
//! modern algorithm of each kind, accepts one Ed25519 user key, and answers any
//! command with [`REPLY`], or Git's fetch command with a fixed list of refs. It proves that a real `ssh` client got a usable
//! signature from the call's agent; it is not a general SSH implementation.

use base64::Engine as _;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair as _, UnparsedPublicKey, ED25519};
use ring::{aead, agreement, digest};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

pub const REPLY: &str = "SSH_PROOF_LOGIN_OK";
const VERSION: &str = "SSH-2.0-AftProofServer";
const CIPHER: &str = "aes256-gcm@openssh.com";

pub fn put_string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

/// Read SSH wire fields, failing on a short packet instead of panicking.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < count {
            return Err(io::Error::other("short SSH packet"));
        }
        let (head, tail) = self.0.split_at(count);
        self.0 = tail;
        Ok(head)
    }
    pub fn byte(&mut self) -> io::Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    pub fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    pub fn string(&mut self) -> io::Result<&'a [u8]> {
        let count = self.u32()? as usize;
        self.bytes(count)
    }
}

/// A synthetic Ed25519 key, generated for one test and kept in memory only.
pub struct Key(Ed25519KeyPair);

impl Key {
    pub fn generate() -> Self {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Self(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap())
    }

    /// The public key in SSH wire form.
    pub fn public(&self) -> Vec<u8> {
        let mut blob = Vec::new();
        put_string(&mut blob, b"ssh-ed25519");
        put_string(&mut blob, self.0.public_key().as_ref());
        blob
    }

    pub fn known_hosts_line(&self, address: SocketAddr) -> String {
        let key = base64::engine::general_purpose::STANDARD.encode(self.public());
        format!("[{}]:{} ssh-ed25519 {key}\n", address.ip(), address.port())
    }

    /// Sign in SSH wire form.
    pub fn sign(&self, data: &[u8]) -> Vec<u8> {
        let mut signature = Vec::new();
        put_string(&mut signature, b"ssh-ed25519");
        put_string(&mut signature, self.0.sign(data).as_ref());
        signature
    }
}

struct Cipher {
    key: aead::LessSafeKey,
    nonce: [u8; 12],
}

impl Cipher {
    fn new(key: &[u8], iv: &[u8]) -> Self {
        Self {
            key: aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).unwrap()),
            nonce: iv.try_into().unwrap(),
        }
    }

    /// AES-GCM in SSH keeps four fixed bytes and counts packets in the other eight.
    fn next_nonce(&mut self) -> aead::Nonce {
        let nonce = aead::Nonce::assume_unique_for_key(self.nonce);
        let count = u64::from_be_bytes(self.nonce[4..].try_into().unwrap());
        self.nonce[4..].copy_from_slice(&count.wrapping_add(1).to_be_bytes());
        nonce
    }
}

struct Transport {
    stream: TcpStream,
    incoming: Option<Cipher>,
    outgoing: Option<Cipher>,
}

impl Transport {
    fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        // The encrypted form leaves the length outside the padded block.
        let (block, counted) = if self.outgoing.is_some() {
            (16, 1)
        } else {
            (8, 5)
        };
        let mut padding = block - (payload.len() + counted) % block;
        if padding < 4 {
            padding += block;
        }
        let length = ((payload.len() + padding + 1) as u32).to_be_bytes();
        let mut body = vec![padding as u8];
        body.extend_from_slice(payload);
        body.resize(body.len() + padding, 0);
        if let Some(cipher) = &mut self.outgoing {
            let nonce = cipher.next_nonce();
            cipher
                .key
                .seal_in_place_append_tag(nonce, aead::Aad::from(length), &mut body)
                .map_err(|_| io::Error::other("SSH encryption failed"))?;
        }
        self.stream.write_all(&length)?;
        self.stream.write_all(&body)
    }

    fn receive(&mut self) -> io::Result<Vec<u8>> {
        loop {
            let mut length = [0; 4];
            self.stream.read_exact(&mut length)?;
            let size = u32::from_be_bytes(length) as usize;
            if !(2..=256 * 1024).contains(&size) {
                return Err(io::Error::other("invalid SSH packet length"));
            }
            let tag = if self.incoming.is_some() { 16 } else { 0 };
            let mut body = vec![0; size + tag];
            self.stream.read_exact(&mut body)?;
            if let Some(cipher) = &mut self.incoming {
                let nonce = cipher.next_nonce();
                cipher
                    .key
                    .open_in_place(nonce, aead::Aad::from(length), &mut body)
                    .map_err(|_| io::Error::other("SSH decryption failed"))?;
            }
            let end = size
                .checked_sub(body[0] as usize)
                .filter(|&end| end > 1)
                .ok_or_else(|| io::Error::other("invalid SSH padding"))?;
            match body[1] {
                2..=4 | 7 => continue, // IGNORE, UNIMPLEMENTED, DEBUG, EXT_INFO
                1 => return Err(io::Error::other("the SSH client disconnected")),
                _ => return Ok(body[1..end].to_vec()),
            }
        }
    }
}

fn hash(parts: &[&[u8]]) -> Vec<u8> {
    let mut context = digest::Context::new(&digest::SHA256);
    for part in parts {
        context.update(part);
    }
    context.finish().as_ref().to_vec()
}

fn read_version(stream: &mut TcpStream) -> io::Result<String> {
    let mut line = Vec::new();
    while !line.ends_with(b"\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
        if line.len() > 255 {
            return Err(io::Error::other("overlong SSH version"));
        }
    }
    let line = String::from_utf8(line).map_err(io::Error::other)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn key_exchange(transport: &mut Transport, host: &Key) -> io::Result<Vec<u8>> {
    let random = SystemRandom::new();
    transport
        .stream
        .write_all(format!("{VERSION}\r\n").as_bytes())?;
    let client_version = read_version(&mut transport.stream)?;
    let mut server_init = vec![20];
    let mut cookie = [0; 16];
    random.fill(&mut cookie).unwrap();
    server_init.extend_from_slice(&cookie);
    for names in [
        "curve25519-sha256",
        "ssh-ed25519",
        CIPHER,
        CIPHER,
        "hmac-sha2-256",
        "hmac-sha2-256",
        "none",
        "none",
        "",
        "",
    ] {
        put_string(&mut server_init, names.as_bytes());
    }
    server_init.extend_from_slice(&[0; 5]);
    transport.send(&server_init)?;
    let client_init = transport.receive()?;
    let request = transport.receive()?;
    let mut reader = Reader(&request);
    if client_init[0] != 20 || reader.byte()? != 30 {
        return Err(io::Error::other("unexpected SSH key exchange message"));
    }
    let client_share = reader.string()?;
    let private = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &random).unwrap();
    let server_share = private.compute_public_key().unwrap();
    let secret = agreement::agree_ephemeral(
        private,
        &agreement::UnparsedPublicKey::new(&agreement::X25519, client_share),
        <[u8]>::to_vec,
    )
    .map_err(|_| io::Error::other("SSH key agreement failed"))?;
    // The shared secret enters the hash as an SSH mpint: no leading zeroes,
    // except one that keeps a high first bit from meaning a negative number.
    let start = secret.iter().position(|&byte| byte != 0).unwrap_or(32);
    let mut integer = Vec::new();
    if secret.get(start).is_some_and(|byte| byte & 0x80 != 0) {
        integer.push(0);
    }
    integer.extend_from_slice(&secret[start..]);
    let mut shared = Vec::new();
    put_string(&mut shared, &integer);

    let host_key = host.public();
    let mut transcript = Vec::new();
    for field in [
        client_version.as_bytes(),
        VERSION.as_bytes(),
        &client_init,
        &server_init,
        &host_key,
        client_share,
        server_share.as_ref(),
    ] {
        put_string(&mut transcript, field);
    }
    transcript.extend_from_slice(&shared);
    let session = hash(&[&transcript]);
    let mut reply = vec![31];
    put_string(&mut reply, &host_key);
    put_string(&mut reply, server_share.as_ref());
    put_string(&mut reply, &host.sign(&session));
    transport.send(&reply)?;
    transport.send(&[21])?;
    let derive = |letter: u8| hash(&[&shared, &session, &[letter], &session]);
    transport.outgoing = Some(Cipher::new(&derive(b'D'), &derive(b'B')[..12]));
    if transport.receive()? != [21] {
        return Err(io::Error::other("expected SSH new keys"));
    }
    transport.incoming = Some(Cipher::new(&derive(b'C'), &derive(b'A')[..12]));
    Ok(session)
}

/// Returns once the login's signature verified against `user_key`.
fn authenticate(
    transport: &mut Transport,
    session: &[u8],
    user: &str,
    user_key: &[u8],
) -> io::Result<()> {
    loop {
        let packet = transport.receive()?;
        let mut reader = Reader(&packet);
        match reader.byte()? {
            5 => {
                let mut accept = vec![6];
                put_string(&mut accept, reader.string()?);
                transport.send(&accept)?;
            }
            50 => {
                let expected_user = reader.string()? == user.as_bytes();
                let service = reader.string()? == b"ssh-connection";
                let mut refuse = vec![51];
                put_string(&mut refuse, b"publickey");
                refuse.push(0);
                if reader.string()? != b"publickey" || !expected_user || !service {
                    transport.send(&refuse)?;
                    continue;
                }
                let signed = reader.byte()? == 1;
                let algorithm = reader.string()?;
                let key = reader.string()?;
                if key != user_key {
                    transport.send(&refuse)?;
                    continue;
                }
                if !signed {
                    let mut usable = vec![60];
                    put_string(&mut usable, algorithm);
                    put_string(&mut usable, key);
                    transport.send(&usable)?;
                    continue;
                }
                let covered = packet.len() - reader.0.len();
                let mut data = Vec::new();
                put_string(&mut data, session);
                data.extend_from_slice(&packet[..covered]);
                let signature = reader.string()?;
                let mut signature = Reader(signature);
                let mut public = Reader(user_key);
                if signature.string()? != b"ssh-ed25519" || public.string()? != b"ssh-ed25519" {
                    return Err(io::Error::other("unexpected SSH signature algorithm"));
                }
                UnparsedPublicKey::new(&ED25519, public.string()?)
                    .verify(&data, signature.string()?)
                    .map_err(|_| io::Error::other("the login signature did not verify"))?;
                return transport.send(&[52]);
            }
            other => return Err(io::Error::other(format!("unexpected SSH message {other}"))),
        }
    }
}

fn run_session(transport: &mut Transport, refs: &[u8]) -> io::Result<()> {
    loop {
        let packet = transport.receive()?;
        let mut reader = Reader(&packet);
        match reader.byte()? {
            80 => {
                reader.string()?;
                if reader.byte()? != 0 {
                    transport.send(&[82])?;
                }
            }
            90 => {
                reader.string()?;
                let channel = reader.u32()?;
                let mut confirm = vec![91];
                for value in [channel, 0, 64 * 1024, 16 * 1024] {
                    confirm.extend_from_slice(&value.to_be_bytes());
                }
                transport.send(&confirm)?;
                run_command(transport, channel, refs)?;
                return Ok(());
            }
            _ => {}
        }
    }
}

fn run_command(transport: &mut Transport, channel: u32, refs: &[u8]) -> io::Result<()> {
    let message = |kind: u8| {
        let mut packet = vec![kind];
        packet.extend_from_slice(&channel.to_be_bytes());
        packet
    };
    loop {
        let packet = transport.receive()?;
        let mut reader = Reader(&packet);
        if reader.byte()? != 98 {
            continue;
        }
        reader.u32()?;
        let request = reader.string()?;
        if reader.byte()? != 0 {
            transport.send(&message(99))?;
        }
        if request != b"exec" && request != b"shell" {
            continue;
        }
        let command = if request == b"exec" {
            reader.string()?
        } else {
            b""
        };
        let fetch = command.starts_with(b"git-upload-pack ");
        let mut data = message(94);
        if fetch {
            put_string(&mut data, refs);
        } else {
            put_string(&mut data, format!("{REPLY}\n").as_bytes());
        }
        transport.send(&data)?;
        // Git answers the list with "0000" when it wants no objects. Ending the
        // session before that makes Git report a broken connection.
        while fetch {
            let packet = transport.receive()?;
            if matches!(packet[0], 94 | 96 | 97) {
                break;
            }
        }
        let mut status = message(98);
        put_string(&mut status, b"exit-status");
        status.extend_from_slice(&[0; 5]);
        transport.send(&status)?;
        transport.send(&message(96))?;
        transport.send(&message(97))?;
        // Keep the socket open until the client has read the reply.
        while transport.receive().is_ok() {}
        return Ok(());
    }
}

/// Serve one login on its own thread. The result says whether a client logged
/// in with a signature that verified against `user_key`. Git's fetch command gets
/// `refs`, the opening message of `git upload-pack`.
pub fn serve_login(
    host: Key,
    user: &'static str,
    user_key: Vec<u8>,
    refs: Vec<u8>,
) -> (SocketAddr, std::thread::JoinHandle<io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(120);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error),
            }
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        let mut transport = Transport {
            stream,
            incoming: None,
            outgoing: None,
        };
        let session = key_exchange(&mut transport, &host)?;
        authenticate(&mut transport, &session, user, &user_key)?;
        run_session(&mut transport, &refs)
    });
    (address, server)
}
