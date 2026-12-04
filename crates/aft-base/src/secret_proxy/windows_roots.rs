//! Export public TLS roots, excluding Windows distrust and restricted EKUs.

use base64::Engine;
use windows_sys::Win32::Security::Cryptography::*;

const NOT_FOUND: u32 = 0x80092004;

struct Store(HCERTSTORE);
impl Drop for Store {
    fn drop(&mut self) {
        unsafe {
            CertCloseStore(self.0, 0);
        }
    }
}

fn system_store(name: &str) -> Result<Store, ()> {
    let name = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let store = unsafe { CertOpenSystemStoreW(0, name.as_ptr()) };
    if store.is_null() {
        Err(())
    } else {
        Ok(Store(store))
    }
}

pub(crate) fn pem() -> Result<Vec<u8>, ()> {
    let roots = system_store("ROOT")?;
    let disallowed = system_store("Disallowed")?;
    let name = "Disallowed\0".encode_utf16().collect::<Vec<_>>();
    let mut machine = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            CERT_SYSTEM_STORE_LOCAL_MACHINE | CERT_STORE_READONLY_FLAG,
            name.as_ptr().cast(),
        )
    };
    if machine.is_null()
        && matches!(
            unsafe { windows_sys::Win32::Foundation::GetLastError() },
            2 | 3 | NOT_FOUND
        )
    {
        machine = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_MEMORY,
                0,
                0,
                CERT_STORE_CREATE_NEW_FLAG,
                std::ptr::null(),
            )
        };
    }
    if machine.is_null() {
        return Err(());
    }
    let machine = Store(machine);
    pem_from_store(&roots, &[&disallowed, &machine])
}

fn pem_from_store(roots: &Store, disallowed: &[&Store]) -> Result<Vec<u8>, ()> {
    let mut pem = Vec::new();
    let mut previous = std::ptr::null();
    loop {
        // Enumeration frees the previous context, including on the last call.
        let context = unsafe { CertEnumCertificatesInStore(roots.0, previous) };
        if context.is_null() {
            if unsafe { windows_sys::Win32::Foundation::GetLastError() } != NOT_FOUND {
                return Err(());
            }
            break;
        }
        previous = context;
        match allowed(context, disallowed) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(()) => {
                unsafe {
                    CertFreeCertificateContext(context);
                }
                return Err(());
            }
        }
        let certificate = unsafe { &*context };
        let der = unsafe {
            std::slice::from_raw_parts(
                certificate.pbCertEncoded,
                certificate.cbCertEncoded as usize,
            )
        };
        pem.extend_from_slice(b"-----BEGIN CERTIFICATE-----\n");
        let encoded = base64::engine::general_purpose::STANDARD.encode(der);
        for line in encoded.as_bytes().chunks(64) {
            pem.extend_from_slice(line);
            pem.push(b'\n');
        }
        pem.extend_from_slice(b"-----END CERTIFICATE-----\n");
    }
    Ok(pem)
}

fn allowed(context: *const CERT_CONTEXT, disallowed: &[&Store]) -> Result<bool, ()> {
    // ROOT enumeration alone doesn't apply the separate Disallowed store.
    for store in disallowed {
        let denied = unsafe {
            CertFindCertificateInStore(
                store.0,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                0,
                CERT_FIND_EXISTING,
                context.cast(),
                std::ptr::null(),
            )
        };
        if !denied.is_null() {
            unsafe {
                CertFreeCertificateContext(denied);
            }
            return Ok(false);
        }
        if unsafe { windows_sys::Win32::Foundation::GetLastError() } != NOT_FOUND {
            return Err(());
        }
    }
    let mut len = 0;
    if unsafe { CertGetEnhancedKeyUsage(context, 0, std::ptr::null_mut(), &mut len) } == 0 {
        return Err(());
    }
    let mut buffer = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
    unsafe {
        windows_sys::Win32::Foundation::SetLastError(0);
    }
    if unsafe { CertGetEnhancedKeyUsage(context, 0, buffer.as_mut_ptr().cast(), &mut len) } == 0 {
        return Err(());
    }
    let usage = unsafe { &*buffer.as_ptr().cast::<CTL_USAGE>() };
    if usage.cUsageIdentifier == 0 {
        // No EKU restriction permits all usages; an explicitly empty list permits none.
        return Ok(unsafe { windows_sys::Win32::Foundation::GetLastError() } == NOT_FOUND);
    }
    for index in 0..usage.cUsageIdentifier as usize {
        let oid =
            unsafe { std::ffi::CStr::from_ptr((*usage.rgpszUsageIdentifier.add(index)).cast()) };
        if oid.to_bytes() == b"1.3.6.1.5.5.7.3.1" {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::pem::PemObject;

    fn memory_store() -> Store {
        let store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_MEMORY,
                0,
                0,
                CERT_STORE_CREATE_NEW_FLAG,
                std::ptr::null(),
            )
        };
        assert!(!store.is_null());
        Store(store)
    }

    fn add(store: &Store, der: &[u8]) {
        assert_ne!(
            unsafe {
                CertAddEncodedCertificateToStore(
                    store.0,
                    X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                    der.as_ptr(),
                    der.len() as u32,
                    CERT_STORE_ADD_ALWAYS,
                    std::ptr::null_mut(),
                )
            },
            0
        );
    }

    #[test]
    fn local_proxy_bundle_excludes_disallowed_and_non_server_auth_windows_roots() {
        let tls = rustls::pki_types::CertificateDer::from_pem_slice(include_bytes!(
            "fixtures/server-auth-root.pem"
        ))
        .unwrap();
        let signing = rustls::pki_types::CertificateDer::from_pem_slice(include_bytes!(
            "fixtures/code-signing-root.pem"
        ))
        .unwrap();
        let roots = memory_store();
        let denied = memory_store();
        add(&roots, &tls);
        add(&roots, &signing);
        let pem = pem_from_store(&roots, &[&denied]).unwrap();
        let certificates = rustls::pki_types::CertificateDer::pem_slice_iter(&pem)
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        assert_eq!(
            certificates,
            vec![tls.clone()],
            "code-signing-only root became a TLS anchor"
        );
        add(&denied, &tls);
        assert!(
            pem_from_store(&roots, &[&denied]).unwrap().is_empty(),
            "explicitly distrusted root became a TLS anchor"
        );
    }
}
