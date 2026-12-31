//! Persistent self-signed TLS identity & LocalSend uppercase SHA-256 DER fingerprint.
use anyhow::{Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, sync::Arc};

const CERT_FILE: &str = "identity.pem";
const KEY_FILE: &str = "identity.key";

#[derive(Clone)]
pub struct Identity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: Arc<PrivateKeyDer<'static>>,
    pub fingerprint: String,
}

impl Identity {
    /// Load persisted cert/key from `data_dir`, or generate ECDSA P-256 self-signed cert.
    pub fn load_or_generate(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let cert_path = data_dir.join(CERT_FILE);
        let key_path = data_dir.join(KEY_FILE);
        if cert_path.is_file()
            && key_path.is_file()
            && let Ok(id) = Self::load(&cert_path, &key_path)
        {
            return Ok(id);
        }
        let (cert_pem, key_pem, cert_der, key_der) = generate_ecdsa_p256()?;
        fs::write(&cert_path, cert_pem.as_bytes())?;
        write_private_file(&key_path, key_pem.as_bytes())?;
        let fingerprint = fingerprint_from_der(cert_der.as_ref());
        Ok(Self {
            cert_der,
            key_der: Arc::new(key_der),
            fingerprint,
        })
    }

    fn load(cert_path: &Path, key_path: &Path) -> Result<Self> {
        let cert_bytes = fs::read(cert_path)?;
        let key_bytes = fs::read(key_path)?;
        let cert_der =
            CertificateDer::from_pem_slice(&cert_bytes).context("No cert in identity.pem")?;
        let key_der =
            PrivateKeyDer::from_pem_slice(&key_bytes).context("No private key in identity.key")?;
        let fingerprint = fingerprint_from_der(cert_der.as_ref());
        Ok(Self {
            cert_der,
            key_der: Arc::new(key_der),
            fingerprint,
        })
    }

    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>> {
        let provider = ring_provider();
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("Failed to configure TLS versions")?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert_der.clone()], self.key_der.clone_key())
            .context("Failed to build rustls ServerConfig")?;
        // HTTP/1.1 only (matches official LocalSend): avoids H2 flow-control caps and multiplexing.
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }

    pub fn client_config(
        &self,
        expected_fingerprint: Option<String>,
    ) -> Result<rustls::ClientConfig> {
        let provider = ring_provider();
        let verifier = Arc::new(LocalSendCertVerifier {
            expected_fingerprint: expected_fingerprint.map(|s| s.to_ascii_uppercase()),
            algs: provider.signature_verification_algorithms,
        });
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("Failed to configure TLS versions")?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![self.cert_der.clone()], self.key_der.clone_key())
            .context("Failed to build rustls ClientConfig")?;
        // HTTP/1.1 only (matches official LocalSend): avoids H2 flow-control throttling on bulk uploads.
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(cfg)
    }
}

#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[allow(deprecated)]
pub fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Uppercase hex SHA-256 of certificate DER bytes (exact LocalSend fingerprint format).
pub fn fingerprint_from_der(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

fn generate_ecdsa_p256() -> Result<(
    String,
    String,
    CertificateDer<'static>,
    PrivateKeyDer<'static>,
)> {
    let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let mut params = rcgen::CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "LocalSend User");
    let cert = params.self_signed(&key_pair)?;
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    let cert_der = cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(key_pair.serialize_der().into());
    Ok((cert_pem, key_pem, cert_der, key_der))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)?;
    }
    Ok(())
}

#[derive(Debug)]
struct LocalSendCertVerifier {
    expected_fingerprint: Option<String>,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for LocalSendCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        if let Some(expected) = &self.expected_fingerprint {
            let actual = fingerprint_from_der(end_entity.as_ref());
            if actual != *expected {
                return Err(TlsError::General(format!(
                    "Peer certificate fingerprint mismatch (expected {expected}, got {actual})"
                )));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn fingerprint_is_uppercase_64_hex_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "hexa-ls-id-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let first = Identity::load_or_generate(&dir).unwrap();
        assert_eq!(first.fingerprint.len(), 64);
        assert!(
            first
                .fingerprint
                .chars()
                .all(|c| matches!(c, '0'..='9' | 'A'..='F'))
        );
        let second = Identity::load_or_generate(&dir).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        let _ = fs::remove_dir_all(dir);
    }
}
