//! Only the listener and proxy TLS/login setup cross the reader boundary.
//! Vault material and response matchers are never part of this format.

use super::{BoundProxy, Continuity, LocalDelivery, ProxyConfig, ProxyError, SecretProxy};
use crate::local_secret::caller::ProcessIdentity;
use rcgen::KeyPair;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use zeroize::Zeroizing;

const VERSION: u8 = 1;
const TOKEN_LEN: usize = 43;
const INVALID: ProxyError = ProxyError::Initialization("proxy hand-over setup");

impl SecretProxy {
    pub fn dispatch_policy(&self) -> (&[String], &[u16], Option<&(std::path::PathBuf, String)>) {
        (
            &self.state.config.scanned_labels,
            &self.state.config.forbidden_loopback_ports,
            self.state.config.consent_context.as_ref(),
        )
    }

    /// Do not persist these bytes or use them as a source of policy. The
    /// replacement supplies its own vault, scopes and command identity.
    pub fn export_setup(&self) -> Result<(TcpListener, Zeroizing<Vec<u8>>), ProxyError> {
        let listener = self
            .listener_copy
            .lock()
            .as_ref()
            .ok_or(ProxyError::Stopped)?
            .try_clone()
            .map_err(|_| INVALID)?;
        let signer = self.state.ca_key.lock();
        let der = signer.as_ref().ok_or(ProxyError::Stopped)?.serialized_der();
        let der_len = u16::try_from(der.len()).map_err(|_| INVALID)?;
        let ca_len = u16::try_from(self.ca_pem.len()).map_err(|_| INVALID)?;
        if self.state.token.len() != TOKEN_LEN {
            return Err(INVALID);
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(
            5 + TOKEN_LEN + der.len() + self.ca_pem.len(),
        ));
        bytes.push(VERSION);
        bytes.extend_from_slice(&der_len.to_be_bytes());
        bytes.extend_from_slice(&ca_len.to_be_bytes());
        bytes.extend_from_slice(self.state.token.as_bytes());
        bytes.extend_from_slice(der);
        bytes.extend_from_slice(self.ca_pem.as_bytes());
        Ok((listener, bytes))
    }

    pub fn restore_setup(
        config: ProxyConfig,
        local: Option<LocalDelivery>,
        leader: ProcessIdentity,
        listener: TcpListener,
        bytes: &[u8],
        continuity: super::Continuity,
    ) -> Result<Self, ProxyError> {
        super::protect_secret_process()?;
        let upstream = aft_base::platform_tls::client_config()
            .map_err(|_| ProxyError::Initialization("TLS settings"))?;
        Self::restore_bound_setup(config, local, leader, listener, bytes, continuity, upstream)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn restore_setup_for_test(
        config: ProxyConfig,
        local: Option<LocalDelivery>,
        leader: ProcessIdentity,
        listener: TcpListener,
        bytes: &[u8],
        continuity: Continuity,
        upstream: rustls::ClientConfig,
    ) -> Result<Self, ProxyError> {
        Self::restore_bound_setup(config, local, leader, listener, bytes, continuity, upstream)
    }

    fn restore_bound_setup(
        config: ProxyConfig,
        local: Option<LocalDelivery>,
        leader: ProcessIdentity,
        listener: TcpListener,
        bytes: &[u8],
        continuity: Continuity,
        upstream: rustls::ClientConfig,
    ) -> Result<Self, ProxyError> {
        let mut bound = decode(leader, listener, bytes)?;
        bound.continuity = Some(continuity);
        Self::start_bound(config, upstream, local, Some(bound))
    }
}

pub(super) fn decode(
    leader: ProcessIdentity,
    listener: TcpListener,
    bytes: &[u8],
) -> Result<BoundProxy, ProxyError> {
    let address = listener.local_addr().map_err(|_| INVALID)?;
    if !matches!(address, SocketAddr::V4(address) if *address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0)
    {
        return Err(INVALID);
    }
    let (header, bytes) = bytes.split_at_checked(5).ok_or(INVALID)?;
    if header[0] != VERSION {
        return Err(INVALID);
    }
    let der_len = usize::from(u16::from_be_bytes([header[1], header[2]]));
    let ca_len = usize::from(u16::from_be_bytes([header[3], header[4]]));
    let (token, bytes) = bytes.split_at_checked(TOKEN_LEN).ok_or(INVALID)?;
    let (der, ca_pem) = bytes.split_at_checked(der_len).ok_or(INVALID)?;
    if ca_pem.len() != ca_len
        || !token
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(INVALID);
    }
    let token = Zeroizing::new(std::str::from_utf8(token).map_err(|_| INVALID)?.to_owned());
    let ca_pem = std::str::from_utf8(ca_pem).map_err(|_| INVALID)?.to_owned();
    let ca_key = KeyPair::try_from(der).map_err(|_| INVALID)?;
    // The v1 issuer has fixed parameters. The old certificate's signature is
    // not needed to sign a leaf; the issuer name and public key must match.
    // Keep serving leaves rooted in the CA already in the command's bundle.
    let ca = BoundProxy::signer(&ca_key)?;
    Ok(BoundProxy {
        listener,
        ca,
        ca_key,
        ca_pem,
        token,
        leader: Some((
            i32::try_from(leader.pid).map_err(|_| INVALID)?,
            leader.start_time,
        )),
        continuity: None,
    })
}
