//! HTTPS: rustls (aws-lc-rs, with post-quantum key exchange) from PEM files.

use std::sync::Arc;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;

use crate::config::Http;

/// The server config for `[http] tls_cert` / `tls_key`, or `None` for plain HTTP.
///
/// # Errors
/// Unreadable or invalid PEM, or a key that doesn't match.
pub fn load(h: &Http) -> Result<Option<ServerConfig>, String> {
    files(h.tls_cert.as_deref(), h.tls_key.as_deref())
}

/// The server config for a PEM chain and key, or `None` without them.
///
/// # Errors
/// Unreadable or invalid PEM, or a key that doesn't match.
pub fn files(
    cert: Option<&std::path::Path>,
    key: Option<&std::path::Path>,
) -> Result<Option<ServerConfig>, String> {
    let (Some(cert), Some(key)) = (cert, key) else {
        return Ok(None);
    };
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|e| format!("http.tls_cert {}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!("http.tls_cert {}: no certificate", cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| format!("http.tls_key {}: {e}", key.display()))?;
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let mut c = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| format!("http.tls_cert / tls_key: {e}"))?;
    c.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Some(c))
}
