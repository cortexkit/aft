//! Smart HTTP repository identity and credentials kept on the proxy side.

use super::custody::Credential;
use super::GitOperation;
use base64::Engine as _;
use zeroize::Zeroizing;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub(crate) operation: GitOperation,
    pub(crate) repository: String,
    pub(crate) credential_path: String,
    pub(crate) request_path: String,
    pub(crate) discovery: bool,
}

impl Endpoint {
    pub fn operation(&self) -> GitOperation {
        self.operation
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn credential_path(&self) -> &str {
        &self.credential_path
    }

    pub fn request_path(&self) -> &str {
        &self.request_path
    }
}

/// Only Git's four Smart HTTP endpoints can use a repository credential.
/// Keep the three path spellings from the request itself. The vault needs the
/// original absolute HTTP request path, not the normalized repository path.
pub(crate) fn classify(method: &hyper::Method, uri: &hyper::Uri) -> Option<Endpoint> {
    if uri.scheme_str().is_some_and(|scheme| scheme != "https") {
        return None;
    }
    let path = uri.path();
    let (repository, operation, discovery) = match (method.as_str(), uri.query()) {
        ("GET", Some("service=git-upload-pack")) => {
            (path.strip_suffix("/info/refs")?, GitOperation::Fetch, true)
        }
        ("GET", Some("service=git-receive-pack")) => {
            (path.strip_suffix("/info/refs")?, GitOperation::Push, true)
        }
        ("POST", None) if path.ends_with("/git-upload-pack") => (
            path.strip_suffix("/git-upload-pack")?,
            GitOperation::Fetch,
            false,
        ),
        ("POST", None) if path.ends_with("/git-receive-pack") => (
            path.strip_suffix("/git-receive-pack")?,
            GitOperation::Push,
            false,
        ),
        _ => return None,
    };
    let credential_path = repository.strip_prefix('/')?;
    let repository = credential_path
        .strip_suffix(".git")
        .unwrap_or(credential_path);
    // Ambiguous path spellings must not acquire credentials for a different
    // repository after an upstream or vault normalizes the URL.
    if repository.is_empty()
        || repository
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || repository
            .bytes()
            .any(|b| b == b'%' || b == b'\\' || b.is_ascii_control())
    {
        return None;
    }
    Some(Endpoint {
        operation,
        repository: repository.to_owned(),
        credential_path: credential_path.to_owned(),
        request_path: path.to_owned(),
        discovery,
    })
}

pub(crate) fn basic(credential: &Credential) -> Zeroizing<Vec<u8>> {
    let mut pair = Zeroizing::new(Vec::with_capacity(
        credential.username.len() + 1 + credential.password.expose().len(),
    ));
    pair.extend_from_slice(&credential.username);
    pair.push(b':');
    pair.extend_from_slice(credential.password.expose());
    let mut header = Zeroizing::new(vec![0; 6 + base64::encoded_len(pair.len(), true).unwrap()]);
    header[..6].copy_from_slice(b"Basic ");
    base64::engine::general_purpose::STANDARD
        .encode_slice(&pair[..], &mut header[6..])
        .expect("base64 buffer has the exact encoded size");
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(method: &str, path: &str, operation: GitOperation, discovery: bool) {
        let endpoint = classify(&method.parse().unwrap(), &path.parse().unwrap()).unwrap();
        assert_eq!(endpoint.operation, operation);
        assert_eq!(endpoint.repository, "org/repo");
        assert_eq!(endpoint.credential_path, "org/repo.git");
        assert_eq!(endpoint.request_path, path.split('?').next().unwrap());
        assert_eq!(endpoint.discovery, discovery);
    }

    #[test]
    fn upload_pack_discovery_is_fetch() {
        endpoint(
            "GET",
            "/org/repo.git/info/refs?service=git-upload-pack",
            GitOperation::Fetch,
            true,
        );
    }

    #[test]
    fn receive_pack_discovery_is_push() {
        endpoint(
            "GET",
            "/org/repo.git/info/refs?service=git-receive-pack",
            GitOperation::Push,
            true,
        );
    }

    #[test]
    fn upload_pack_post_is_fetch() {
        endpoint(
            "POST",
            "/org/repo.git/git-upload-pack",
            GitOperation::Fetch,
            false,
        );
    }

    #[test]
    fn receive_pack_post_is_push() {
        endpoint(
            "POST",
            "/org/repo.git/git-receive-pack",
            GitOperation::Push,
            false,
        );
    }

    #[test]
    fn lfs_web_api_and_ambiguous_paths_are_not_smart_http() {
        for (method, path) in [
            (
                "GET",
                "http://example.test/org/repo.git/info/refs?service=git-upload-pack",
            ),
            ("POST", "/org/repo.git/info/lfs/objects/batch"),
            ("GET", "/org/repo"),
            ("GET", "/api/repos/org/repo"),
            ("GET", "/org/repo.git/info/refs"),
            ("GET", "/org/repo.git/info/refs?service=other"),
            (
                "POST",
                "/org/repo.git/git-receive-pack?service=git-receive-pack",
            ),
            ("GET", "/org/../repo/info/refs?service=git-upload-pack"),
            ("GET", "/org/%72epo/info/refs?service=git-upload-pack"),
            ("GET", "/org//repo/info/refs?service=git-upload-pack"),
        ] {
            assert!(
                classify(&method.parse().unwrap(), &path.parse().unwrap()).is_none(),
                "{path}"
            );
        }
    }

    #[test]
    fn basic_auth_encodes_colons_and_non_utf8_token_bytes() {
        let credential = Credential {
            username: Zeroizing::new(b"user".to_vec()),
            password: crate::secret::vault::Material::new(vec![b't', b':', 0xff, 0]),
        };
        assert_eq!(&*basic(&credential), b"Basic dXNlcjp0Ov8A");
    }
}
