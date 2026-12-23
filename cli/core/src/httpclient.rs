//! Shared HTTP client construction for every device→cloud call.
//!
//! TLS trust is a property of the artifact: the binary ships its own Mozilla
//! root set (D-0011) and never reads the OS trust store. Cloud agent runtimes
//! (Claude Code on the web, Cursor cloud agents) break that assumption — all
//! egress is re-terminated by a security proxy whose CA is known only inside
//! the VM — so [`ENV_EXTRA_CA_CERTS`] lets an operator *add* trust anchors for
//! one process, without ever swapping the bundled store out. The env var names
//! a PEM bundle file; every certificate in it is appended to the default root
//! set. Deliberately not `SSL_CERT_FILE`: an inherited variable from an
//! unrelated toolchain must not silently widen what this binary trusts.
//!
//! Never-brick posture (same as `identity::env_key`): a missing or malformed
//! bundle logs a warning and yields the default client — a typo can't take
//! sync offline harder than the proxy already does.
//!
//! The rustls config is built here, not by reqwest: provider (aws-lc-rs), key
//! exchange order and roots are all explicit (DIRASH-0075). reqwest is compiled
//! without a provider, so a client built any other way panics instead of
//! quietly using different TLS settings.

use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::pki_types::{pem::PemObject, CertificateDer};
use rustls::{ClientConfig, RootCertStore};
use std::sync::Arc;

/// Env var naming a PEM bundle whose certificates are appended to the bundled
/// roots. Additive only; unset or blank means bundled roots alone.
pub const ENV_EXTRA_CA_CERTS: &str = "DIRA_EXTRA_CA_CERTS";

/// Start a [`reqwest::ClientBuilder`] with dira's TLS settings applied.
/// Callers chain their own pool/timeout settings and `build()`.
pub fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().use_preconfigured_tls(tls_config(root_store()))
}

/// The hybrid X25519MLKEM768 first, then the classical groups for servers that
/// do not speak it. Spelled out rather than taken from the provider's default,
/// so a rustls upgrade cannot reorder it.
fn tls_config(roots: RootCertStore) -> ClientConfig {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        kx_group::X25519MLKEM768,
        kx_group::X25519,
        kx_group::SECP256R1,
        kx_group::SECP384R1,
    ];
    ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("the aws-lc-rs provider supports TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// The bundled Mozilla roots, plus whatever [`ENV_EXTRA_CA_CERTS`] adds.
fn root_store() -> RootCertStore {
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let Some(path) = env_bundle_path() else {
        return roots;
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("{ENV_EXTRA_CA_CERTS} names an unreadable file ({path}); ignoring: {e}");
            return roots;
        }
    };
    match add_pem_roots(&mut roots, &bytes) {
        (0, 0) => {
            tracing::warn!("{ENV_EXTRA_CA_CERTS} bundle ({path}) holds no certificates; ignoring")
        }
        (0, failed) => tracing::warn!(
            "{ENV_EXTRA_CA_CERTS} bundle ({path}) holds {failed} certificate block(s), \
             none of which parsed; ignoring"
        ),
        (n, 0) => tracing::debug!("added {n} extra CA root(s) from {ENV_EXTRA_CA_CERTS} ({path})"),
        (n, failed) => tracing::warn!(
            "added {n} extra CA root(s) from {ENV_EXTRA_CA_CERTS} ({path}); {failed} \
             certificate block(s) in the bundle did not parse and were skipped"
        ),
    }
    roots
}

/// Add every usable certificate in a PEM bundle to `roots`. Returns how many
/// were added and how many blocks were not usable (bad base64, truncated DER).
/// Each block is judged on its own, so one corrupt block never costs the rest.
fn add_pem_roots(roots: &mut RootCertStore, bytes: &[u8]) -> (usize, usize) {
    let mut added = 0;
    let mut failed = 0;
    for block in pem_certificate_blocks(bytes) {
        let ok = CertificateDer::from_pem_slice(block.as_bytes())
            .is_ok_and(|cert| roots.add(cert).is_ok());
        if ok {
            added += 1;
        } else {
            failed += 1;
        }
    }
    (added, failed)
}

/// Split a PEM bundle into its individual `CERTIFICATE` blocks (as raw text
/// slices, unparsed). Splits on the PEM `-----BEGIN/END CERTIFICATE-----`
/// markers rather than handing the whole file to a PEM iterator, which can stop
/// at the first corrupt block.
fn pem_certificate_blocks(bytes: &[u8]) -> Vec<&str> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";

    // `from_utf8` (not `_lossy`): a lossy replacement would shift every byte
    // offset found below, silently corrupting the slice bounds. Bytes this
    // module cares about (the PEM markers, base64) are always valid UTF-8;
    // any real-world file that CONTAINS invalid UTF-8 has no PEM structure a
    // human wrote on purpose, so treating it as "zero blocks found" (same
    // outcome `from_utf8_lossy` would eventually reach anyway, once every
    // corrupted marker fails to match) is the correct, simpler answer.
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let after_begin = &rest[start..];
        // Markers are ASCII, so these byte offsets always land on char
        // boundaries — safe to slice `rest` with them directly.
        let Some(end_rel) = after_begin.find(END) else {
            break; // an unterminated block — nothing further to scan.
        };
        let block_end = start + end_rel + END.len();
        blocks.push(&rest[start..block_end]);
        rest = &rest[block_end..];
    }
    blocks
}

/// The bundle path from the env, or `None` when unset/blank (blank means "not
/// configured" — see [`crate::env::non_blank`]).
fn env_bundle_path() -> Option<String> {
    crate::env::non_blank(ENV_EXTRA_CA_CERTS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    /// Env vars are process-global; serialize the tests that touch this one.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Restore-on-drop guard so a panicking test can't leak the env var into
    /// its neighbors.
    struct ClearEnv;
    impl Drop for ClearEnv {
        fn drop(&mut self) {
            std::env::remove_var(ENV_EXTRA_CA_CERTS);
        }
    }

    /// A static self-signed EC cert: a syntactically valid PEM bundle for the
    /// happy path. The key it belongs to was discarded at generation time.
    const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBjzCCATWgAwIBAgIUXpXnKLVhiwKnNTTzd0Lq8PEqc1swCgYIKoZIzj0EAwIw\n\
HTEbMBkGA1UEAwwSZGlyYS10ZXN0LWV4dHJhLWNhMB4XDTI2MDgyNDIxMzgwNFoX\n\
DTM2MDgyMTIxMzgwNFowHTEbMBkGA1UEAwwSZGlyYS10ZXN0LWV4dHJhLWNhMFkw\n\
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEv0BvAbB12CZdMapl2zG1Gd+7LMqtK5P6\n\
XJu9r/nnwsGUVYvwb4rFIIlT16d2Ot2+PXpbSvJ/XjOllJL4SgWUdqNTMFEwHQYD\n\
VR0OBBYEFBmXk5aaeMPHN6gYZrA75skD+jWAMB8GA1UdIwQYMBaAFBmXk5aaeMPH\n\
N6gYZrA75skD+jWAMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIh\n\
AIa/+iicnZ47YGmniv6mgKzdM7pQolt/98xNEY98lkQoAiBkcCiW3rF2f8Inx2Nk\n\
o4qY+uwjZ5ussV1DKK74M2cH+Q==\n\
-----END CERTIFICATE-----\n";

    /// A second, distinct self-signed EC cert (different key/subject from
    /// `TEST_CA_PEM`), for a bundle with more than one certificate.
    const TEST_CA_PEM_2: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBkjCCATmgAwIBAgIUUJyNOCSgyIOau2bpb3D3mQ4KtLgwCgYIKoZIzj0EAwIw\n\
HzEdMBsGA1UEAwwUZGlyYS10ZXN0LWV4dHJhLWNhLTIwHhcNMjYwOTAyMTQxMDU4\n\
WhcNMzYwODMwMTQxMDU4WjAfMR0wGwYDVQQDDBRkaXJhLXRlc3QtZXh0cmEtY2Et\n\
MjBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABNXKLUTtsxp7jc6sdYA79N27CWzv\n\
zGdbITXXAJ3sNf6rm6y5eHtSSa3ZELbfKKmLO3gvGtfFSifgmPNnMwXW57SjUzBR\n\
MB0GA1UdDgQWBBR6ZwPFhDj8uF0fG5gMR62xB8eOuTAfBgNVHSMEGDAWgBR6ZwPF\n\
hDj8uF0fG5gMR62xB8eOuTAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cA\n\
MEQCIB/DAliMSa4Ex7V/7X1SuzhsobzIYWOH60PMAOTgD53aAiAMW7Lq1xo5RwwA\n\
MND1KS6AlAZf4uB9Gu2l3c2EOrC68Q==\n\
-----END CERTIFICATE-----\n";

    #[test]
    fn unset_or_blank_env_yields_default_builder() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _clear = ClearEnv;
        std::env::remove_var(ENV_EXTRA_CA_CERTS);
        builder().build().expect("default client must build");
        std::env::set_var(ENV_EXTRA_CA_CERTS, "   ");
        builder().build().expect("blank value reads as unset");
    }

    #[test]
    fn unreadable_or_garbage_bundle_never_bricks_the_client() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _clear = ClearEnv;

        // Missing file: warn-and-continue.
        std::env::set_var(ENV_EXTRA_CA_CERTS, "/nonexistent/dira-extra-ca.pem");
        builder().build().expect("missing bundle must not brick");

        // Garbage contents: warn-and-continue.
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(b"not a pem bundle").unwrap();
        std::env::set_var(ENV_EXTRA_CA_CERTS, f.path());
        builder().build().expect("garbage bundle must not brick");
    }

    #[test]
    fn valid_bundle_builds_with_extra_roots() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _clear = ClearEnv;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(TEST_CA_PEM.as_bytes()).unwrap();
        std::env::set_var(ENV_EXTRA_CA_CERTS, f.path());
        builder()
            .build()
            .expect("bundle with one valid cert must build");
    }

    /// A bundle with a corrupt block between good ones must keep the good ones.
    /// Named in DIRASH-0033's `checks:`.
    #[test]
    fn partial_bundle_loads_the_valid_cert_and_skips_the_corrupt_one() {
        let corrupt = "-----BEGIN CERTIFICATE-----\n\
not valid base64 !!! ###\n\
-----END CERTIFICATE-----\n";
        // Decodes, but is not a certificate.
        let not_a_cert =
            "-----BEGIN CERTIFICATE-----\naGVsbG8gd29ybGQ=\n-----END CERTIFICATE-----\n";
        let mut roots = RootCertStore::empty();
        let bundle = format!("{TEST_CA_PEM}{corrupt}{not_a_cert}{TEST_CA_PEM_2}");
        assert_eq!(add_pem_roots(&mut roots, bundle.as_bytes()), (2, 2));
        assert_eq!(roots.len(), 2);
    }

    /// The extra roots are added to the bundled set, never instead of it
    /// (D-0011, DIRASH-0033).
    #[test]
    fn extra_roots_are_added_to_the_bundled_set() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _clear = ClearEnv;
        let bundled = webpki_roots::TLS_SERVER_ROOTS.len();
        assert!(bundled > 50, "the Mozilla set ships in the binary");
        std::env::remove_var(ENV_EXTRA_CA_CERTS);
        assert_eq!(root_store().len(), bundled);
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(TEST_CA_PEM.as_bytes()).unwrap();
        std::env::set_var(ENV_EXTRA_CA_CERTS, f.path());
        assert_eq!(root_store().len(), bundled + 1);
    }

    /// Serve one HTTPS request on localhost, offering `groups`, and return the
    /// key exchange group a client from [`builder`] negotiated.
    async fn negotiated_with(
        groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> rustls::NamedGroup {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
        use std::io::Read;

        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();

        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = groups;
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            let mut conn = rustls::ServerConnection::new(Arc::new(server)).unwrap();
            let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
            let _ = tls.read(&mut [0; 1024]).unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .unwrap();
            conn.negotiated_key_exchange_group().unwrap().name()
        });

        let client = {
            let _guard = ENV_LOCK.lock().unwrap();
            let _clear = ClearEnv;
            let mut f = tempfile::NamedTempFile::new().unwrap();
            f.write_all(ca.pem().as_bytes()).unwrap();
            std::env::set_var(ENV_EXTRA_CA_CERTS, f.path());
            builder().no_proxy().build().unwrap()
        };
        let resp = client
            .get(format!("https://localhost:{port}/"))
            .send()
            .await
            .expect("the handshake must succeed");
        assert!(resp.status().is_success());
        served.join().unwrap()
    }

    #[tokio::test]
    async fn the_client_negotiates_x25519mlkem768() {
        let group = negotiated_with(aws_lc_rs::ALL_KX_GROUPS.to_vec()).await;
        assert_eq!(group, rustls::NamedGroup::X25519MLKEM768);
    }

    /// A server without the hybrid group still works.
    #[tokio::test]
    async fn a_classical_server_still_connects() {
        let group = negotiated_with(vec![kx_group::X25519]).await;
        assert_eq!(group, rustls::NamedGroup::X25519);
    }
}
