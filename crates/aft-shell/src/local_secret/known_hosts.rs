//! Host trust is read by AFT, never delegated to the connecting client's config.

use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{hmac, signature};
use std::path::{Path, PathBuf};

/// Only these files supply host trust. In particular, a client's `-F` cannot
/// select a different trust database.
pub fn paths(home: &Path) -> Vec<PathBuf> {
    let mut paths = vec![
        home.join(".ssh/known_hosts"),
        home.join(".ssh/known_hosts2"),
    ];
    #[cfg(windows)]
    if let Some(program_data) = std::env::var_os("ProgramData") {
        paths.push(PathBuf::from(&program_data).join("ssh/ssh_known_hosts"));
        paths.push(PathBuf::from(program_data).join("ssh/ssh_known_hosts2"));
    }
    #[cfg(not(windows))]
    {
        paths.push(PathBuf::from("/etc/ssh/ssh_known_hosts"));
        paths.push(PathBuf::from("/etc/ssh/ssh_known_hosts2"));
    }
    paths
}

/// A writable trust file is not evidence of trust, even if its current contents
/// happen to match. Canonicalization also rejects symlinks into writable roots.
pub fn trusted(
    host: &str,
    port: u16,
    key: &[u8],
    home: &Path,
    roots: &[PathBuf],
    now: u64,
) -> bool {
    let text = paths(home)
        .into_iter()
        .filter_map(|path| read_protected(&path, roots))
        .collect::<Vec<_>>()
        .join("\n");
    trust_text(&text, host, port, key, now)
}

fn read_protected(path: &Path, roots: &[PathBuf]) -> Option<String> {
    let path = path.canonicalize().ok()?;
    if !path.is_file() {
        return None;
    }
    for root in roots {
        if !root.is_absolute() {
            return None;
        }
        match root.canonicalize() {
            Ok(root) if path.starts_with(&root) => return None,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    std::fs::read_to_string(path).ok()
}

fn trust_text(text: &str, host: &str, port: u16, key: &[u8], now: u64) -> bool {
    let lookup = if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    };
    let certificate = certificate(key);
    let mut accepted = false;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(first) = fields.next() else { continue };
        if first.starts_with('#') {
            continue;
        }
        let (marker, hosts) = if first.starts_with('@') {
            (first, fields.next().unwrap_or(""))
        } else {
            ("", first)
        };
        if !matches_host(hosts, &lookup) {
            continue;
        }
        let Some(algorithm) = fields.next() else {
            continue;
        };
        let Some(encoded) = fields.next() else {
            continue;
        };
        let Ok(listed) = STANDARD.decode(encoded) else {
            continue;
        };
        if Reader::new(&listed).string() != Some(algorithm.as_bytes()) {
            continue;
        }
        if marker == "@revoked"
            && (listed == key
                || certificate
                    .as_ref()
                    .is_some_and(|cert| listed == cert.ca || listed == cert.subject))
        {
            return false;
        }
        if let Some(cert) = &certificate {
            if marker == "@cert-authority" && listed == cert.ca && cert.valid(host, now) {
                accepted = true;
            }
        } else if marker.is_empty() && listed == key && !is_certificate(key) {
            accepted = true;
        }
    }
    accepted
}

fn matches_host(patterns: &str, host: &str) -> bool {
    let mut positive = false;
    for pattern in patterns.split(',') {
        let (negated, pattern) = pattern
            .strip_prefix('!')
            .map_or((false, pattern), |p| (true, p));
        let matched = if let Some(hash) = pattern.strip_prefix("|1|") {
            hash.split_once('|').is_some_and(|(salt, expected)| {
                let (Ok(salt), Ok(expected)) = (STANDARD.decode(salt), STANDARD.decode(expected))
                else {
                    return false;
                };
                hmac::verify(
                    &hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &salt),
                    host.as_bytes(),
                    &expected,
                )
                .is_ok()
            })
        } else {
            // Square brackets are literal here: `[host]:port` is not a glob class.
            let expression = format!(
                "^{}$",
                regex::escape(pattern)
                    .replace("\\*", ".*")
                    .replace("\\?", ".")
            );
            regex::RegexBuilder::new(&expression)
                .case_insensitive(true)
                .build()
                .is_ok_and(|r| r.is_match(host))
        };
        if matched && negated {
            return false;
        }
        positive |= matched;
    }
    positive
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    pub(super) offset: usize,
}
impl<'a> Reader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }
    pub(super) fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.offset.checked_add(n)?;
        let result = self.bytes.get(self.offset..end)?;
        self.offset = end;
        Some(result)
    }
    pub(super) fn byte(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }
    pub(super) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.bytes(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.bytes(8)?.try_into().ok()?))
    }
    pub(super) fn string(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.bytes(n)
    }
    pub(super) fn done(&self) -> bool {
        self.offset == self.bytes.len()
    }
}

pub(super) fn put_string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

fn is_certificate(key: &[u8]) -> bool {
    Reader::new(key)
        .string()
        .is_some_and(|a| a.ends_with(b"-cert-v01@openssh.com"))
}

struct Certificate<'a> {
    subject: Vec<u8>,
    ca: &'a [u8],
    signed: &'a [u8],
    signature: &'a [u8],
    kind: u32,
    principals: &'a [u8],
    after: u64,
    before: u64,
    critical: &'a [u8],
}
impl Certificate<'_> {
    fn valid(&self, host: &str, now: u64) -> bool {
        if self.kind != 2 || now < self.after || now >= self.before || !self.critical.is_empty() {
            return false;
        }
        let mut principals = Reader::new(self.principals);
        let mut found = false;
        while !principals.done() {
            let Some(principal) = principals.string() else {
                return false;
            };
            found |= principal.eq_ignore_ascii_case(host.as_bytes());
        }
        found && verify_signature(self.ca, self.signed, self.signature)
    }
}

fn certificate(key: &[u8]) -> Option<Certificate<'_>> {
    let mut r = Reader::new(key);
    let algorithm = r.string()?;
    let algorithm = algorithm.strip_suffix(b"-cert-v01@openssh.com")?;
    let mut subject = Vec::new();
    put_string(&mut subject, algorithm);
    r.string()?; // nonce
    let count = match algorithm {
        b"ssh-ed25519" => 1,
        b"ssh-rsa" => 2,
        b"ecdsa-sha2-nistp256" | b"ecdsa-sha2-nistp384" => 2,
        _ => return None,
    };
    for _ in 0..count {
        put_string(&mut subject, r.string()?);
    }
    r.u64()?; // serial
    let kind = r.u32()?;
    r.string()?; // key id
    let principals = r.string()?;
    let after = r.u64()?;
    let before = r.u64()?;
    let critical = r.string()?;
    r.string()?; // extensions
    if !r.string()?.is_empty() {
        return None;
    } // reserved
    let ca = r.string()?;
    let signed = &key[..r.offset];
    let signature = r.string()?;
    if !r.done() {
        return None;
    }
    Some(Certificate {
        subject,
        ca,
        signed,
        signature,
        kind,
        principals,
        after,
        before,
        critical,
    })
}

/// Separate unsupported cryptography from a malformed or invalid signature so
/// the caller can report the key-type refusal rather than a session failure.
pub(super) fn unsupported_key(key: &[u8]) -> Option<String> {
    let mut r = Reader::new(key);
    let algorithm = r.string()?;
    let base = algorithm
        .strip_suffix(b"-cert-v01@openssh.com")
        .unwrap_or(algorithm);
    if !matches!(
        base,
        b"ssh-ed25519" | b"ssh-rsa" | b"ecdsa-sha2-nistp256" | b"ecdsa-sha2-nistp384"
    ) {
        return Some(String::from_utf8_lossy(algorithm).into_owned());
    }
    if base == b"ssh-rsa" {
        if base != algorithm {
            r.string()?;
        }
        r.string()?; // exponent
        let modulus = r.string()?;
        if unsigned(modulus).len() < 256 {
            return Some(String::from_utf8_lossy(algorithm).into_owned());
        }
    }
    None
}

pub(super) fn unsupported_signature(key: &[u8], signature: &[u8]) -> Option<String> {
    if let Some(algorithm) = unsupported_key(key) {
        return Some(algorithm);
    }
    let algorithm = Reader::new(signature).string()?;
    if matches!(
        algorithm,
        b"ssh-ed25519"
            | b"rsa-sha2-256"
            | b"rsa-sha2-512"
            | b"ecdsa-sha2-nistp256"
            | b"ecdsa-sha2-nistp384"
    ) {
        None
    } else {
        Some(String::from_utf8_lossy(algorithm).into_owned())
    }
}

/// Verify SSH wire-format signatures for host binds, certificates, and backend
/// replies. Unknown algorithms fail closed rather than delegating verification.
pub(super) fn verify_signature(key: &[u8], data: &[u8], signature: &[u8]) -> bool {
    let subject;
    let key = if is_certificate(key) {
        let Some(cert) = certificate(key) else {
            return false;
        };
        subject = cert.subject;
        subject.as_slice()
    } else {
        key
    };
    let mut k = Reader::new(key);
    let mut s = Reader::new(signature);
    let (Some(algorithm), Some(sig_algorithm), Some(sig)) = (k.string(), s.string(), s.string())
    else {
        return false;
    };
    if !s.done() {
        return false;
    }
    match (algorithm, sig_algorithm) {
        (b"ssh-ed25519", b"ssh-ed25519") => k.string().is_some_and(|public| {
            k.done()
                && signature::UnparsedPublicKey::new(&signature::ED25519, public)
                    .verify(data, sig)
                    .is_ok()
        }),
        (b"ssh-rsa", b"rsa-sha2-256" | b"rsa-sha2-512") => {
            let (Some(e), Some(n)) = (k.string(), k.string()) else {
                return false;
            };
            let algorithm = if sig_algorithm == b"rsa-sha2-256" {
                &signature::RSA_PKCS1_2048_8192_SHA256
            } else {
                &signature::RSA_PKCS1_2048_8192_SHA512
            };
            k.done()
                && signature::RsaPublicKeyComponents {
                    n: unsigned(n),
                    e: unsigned(e),
                }
                .verify(algorithm, data, sig)
                .is_ok()
        }
        (b"ecdsa-sha2-nistp256", b"ecdsa-sha2-nistp256")
        | (b"ecdsa-sha2-nistp384", b"ecdsa-sha2-nistp384") => {
            let (Some(curve), Some(public)) = (k.string(), k.string()) else {
                return false;
            };
            let (size, verifier) = if algorithm == b"ecdsa-sha2-nistp256" && curve == b"nistp256" {
                (32, &signature::ECDSA_P256_SHA256_FIXED)
            } else if algorithm == b"ecdsa-sha2-nistp384" && curve == b"nistp384" {
                (48, &signature::ECDSA_P384_SHA384_FIXED)
            } else {
                return false;
            };
            let mut parts = Reader::new(sig);
            let (Some(r), Some(s)) = (parts.string(), parts.string()) else {
                return false;
            };
            let (r, s) = (unsigned(r), unsigned(s));
            if !k.done() || !parts.done() || r.len() > size || s.len() > size {
                return false;
            }
            let mut fixed = vec![0; 2 * size];
            fixed[size - r.len()..size].copy_from_slice(r);
            fixed[2 * size - s.len()..].copy_from_slice(s);
            signature::UnparsedPublicKey::new(verifier, public)
                .verify(data, &fixed)
                .is_ok()
        }
        _ => false,
    }
}
fn unsigned(mut n: &[u8]) -> &[u8] {
    while n.first() == Some(&0) {
        n = &n[1..];
    }
    n
}

#[cfg(test)]
pub(super) fn test_key(seed: u8) -> (signature::Ed25519KeyPair, Vec<u8>) {
    use signature::KeyPair;
    let pair = signature::Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    let mut key = Vec::new();
    put_string(&mut key, b"ssh-ed25519");
    put_string(&mut key, pair.public_key().as_ref());
    (pair, key)
}

#[cfg(test)]
pub(super) fn test_signature(pair: &signature::Ed25519KeyPair, data: &[u8]) -> Vec<u8> {
    let mut sig = Vec::new();
    put_string(&mut sig, b"ssh-ed25519");
    put_string(&mut sig, pair.sign(data).as_ref());
    sig
}

#[cfg(test)]
mod tests {
    use super::*;
    fn line(marker: &str, hosts: &str, key: &[u8]) -> String {
        format!("{marker} {hosts} ssh-ed25519 {}\n", STANDARD.encode(key))
    }

    #[test]
    fn plain_hashed_and_port_entries_require_the_approved_host() {
        let (_, key) = test_key(1);
        assert!(trust_text(&line("", "host", &key), "host", 22, &key, 100));
        assert!(!trust_text(&line("", "other", &key), "host", 22, &key, 100));
        assert!(!trust_text("", "host", 22, &key, 100));
        assert!(trust_text(
            &line("", "[host]:2222", &key),
            "host",
            2222,
            &key,
            100
        ));
        assert!(!trust_text(
            &line("", "[host]:2222", &key),
            "host",
            22,
            &key,
            100
        ));
        let salt = b"01234567890123456789";
        let hash = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, salt),
            b"[host]:2222",
        );
        let pattern = format!("|1|{}|{}", STANDARD.encode(salt), STANDARD.encode(hash));
        assert!(trust_text(
            &line("", &pattern, &key),
            "host",
            2222,
            &key,
            100
        ));
        assert!(!trust_text(
            &line("", &pattern, &key),
            "other",
            2222,
            &key,
            100
        ));
        assert!(!trust_text(
            &line("", "*,!host", &key),
            "host",
            22,
            &key,
            100
        ));
    }

    #[test]
    fn revocation_wins_in_either_file_order() {
        let (_, key) = test_key(1);
        let normal = line("", "host", &key);
        let revoked = line("@revoked", "host", &key);
        assert!(!trust_text(
            &(normal.clone() + &revoked),
            "host",
            22,
            &key,
            100
        ));
        assert!(!trust_text(&(revoked + &normal), "host", 22, &key, 100));
    }

    fn cert(
        ca: &signature::Ed25519KeyPair,
        ca_key: &[u8],
        principal: &[u8],
        after: u64,
        before: u64,
        kind: u32,
        critical: &[u8],
    ) -> Vec<u8> {
        use signature::KeyPair;
        let (subject, _) = test_key(2);
        let mut cert = Vec::new();
        put_string(&mut cert, b"ssh-ed25519-cert-v01@openssh.com");
        put_string(&mut cert, b"nonce");
        put_string(&mut cert, subject.public_key().as_ref());
        cert.extend_from_slice(&1u64.to_be_bytes());
        cert.extend_from_slice(&kind.to_be_bytes());
        put_string(&mut cert, b"host certificate");
        let mut principals = Vec::new();
        put_string(&mut principals, principal);
        put_string(&mut cert, &principals);
        cert.extend_from_slice(&after.to_be_bytes());
        cert.extend_from_slice(&before.to_be_bytes());
        put_string(&mut cert, critical);
        put_string(&mut cert, b"");
        put_string(&mut cert, b"");
        put_string(&mut cert, ca_key);
        let signature = test_signature(ca, &cert);
        put_string(&mut cert, &signature);
        cert
    }

    #[test]
    fn host_certificates_require_valid_ca_principal_time_type_and_options() {
        let (ca, key) = test_key(3);
        let trusted = line("@cert-authority", "host", &key);
        let good = cert(&ca, &key, b"host", 10, 200, 2, b"");
        assert!(trust_text(&trusted, "host", 22, &good, 100));
        for bad in [
            cert(&ca, &key, b"other", 10, 200, 2, b""),
            cert(&ca, &key, b"host", 101, 200, 2, b""),
            cert(&ca, &key, b"host", 10, 100, 2, b""),
            cert(&ca, &key, b"host", 10, 200, 1, b""),
            cert(&ca, &key, b"host", 10, 200, 2, b"critical"),
        ] {
            assert!(!trust_text(&trusted, "host", 22, &bad, 100));
        }
        let (_, wrong) = test_key(4);
        assert!(!trust_text(
            &line("@cert-authority", "host", &wrong),
            "host",
            22,
            &good,
            100
        ));
        assert!(!trust_text(
            &(trusted.clone() + &line("@revoked", "host", &key)),
            "host",
            22,
            &good,
            100
        ));
        let (_, subject) = test_key(2);
        assert!(!trust_text(
            &(trusted.clone() + &line("@revoked", "host", &subject)),
            "host",
            22,
            &good,
            100
        ));
        let mut damaged = good;
        *damaged.last_mut().unwrap() ^= 1;
        assert!(!trust_text(&trusted, "host", 22, &damaged, 100));
    }

    #[test]
    fn writable_known_hosts_files_and_symlinks_do_not_count() {
        let scratch = crate::test_support::manifest_dir().join("../../target/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let home = tempfile::tempdir_in(scratch).unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        let (_, key) = test_key(1);
        std::fs::write(home.path().join(".ssh/known_hosts"), line("", "host", &key)).unwrap();
        assert!(trusted("host", 22, &key, home.path(), &[], 100));
        assert!(!trusted(
            "host",
            22,
            &key,
            home.path(),
            &[home.path().to_path_buf()],
            100
        ));
        #[cfg(unix)]
        {
            let real = home.path().join("writable");
            std::fs::create_dir(&real).unwrap();
            std::fs::rename(home.path().join(".ssh/known_hosts"), real.join("planted")).unwrap();
            std::os::unix::fs::symlink(real.join("planted"), home.path().join(".ssh/known_hosts"))
                .unwrap();
            assert!(!trusted("host", 22, &key, home.path(), &[real], 100));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_system_paths_use_program_data_not_c_etc() {
        let paths = paths(Path::new(r"C:\Users\fixture"));
        assert!(!paths.iter().any(|p| p.starts_with(r"C:\etc")));
        let program_data = PathBuf::from(std::env::var_os("ProgramData").unwrap());
        assert!(paths.contains(&program_data.join("ssh/ssh_known_hosts")));
        assert!(paths.contains(&program_data.join("ssh/ssh_known_hosts2")));
    }
}
