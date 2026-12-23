use rcgen::generate_simple_self_signed;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use std::io;
use std::sync::Arc;

pub fn generate_self_signed_cert(cert_path: &str, key_path: &str) -> io::Result<()> {
    let certified_key =
        generate_simple_self_signed(vec!["localhost".to_string()]).map_err(io::Error::other)?;

    let pem_cert = certified_key.cert.pem();
    let pem_key = certified_key.key_pair.serialize_pem();

    std::fs::write(cert_path, pem_cert)?;
    std::fs::write(key_path, pem_key)?;

    Ok(())
}

pub fn load_tls_config(cert_path: &str, key_path: &str) -> io::Result<ServerConfig> {
    build_tls_config(cert_path, key_path, false)
}

/// Builds a TLS 1.2-only server config for TDS 7.x (`0x12`-wrapped PRELOGIN)
/// upgrades. Java 17 JSSE / `mssql-jdbc` 12.x fails with `bad_record_mac` if
/// TLS 1.3 is negotiated inside TDS 7.x framing, whereas TDS 8.0 (`0x16` raw
/// TLS-first) works cleanly with TLS 1.3 + ALPN `tds/8.0`.
pub fn load_tls12_config(cert_path: &str, key_path: &str) -> io::Result<ServerConfig> {
    build_tls_config(cert_path, key_path, true)
}

fn build_tls_config(
    cert_path: &str,
    key_path: &str,
    tls12_only: bool,
) -> io::Result<ServerConfig> {
    let cert_data = std::fs::read(cert_path)?;
    let key_data = std::fs::read(key_path)?;

    let cert = CertificateDer::from_pem_slice(&cert_data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("No certificate found: {e}")))?;

    let private_key = PrivateKeyDer::from_pem_slice(&key_data)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("No private key found: {e}")))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = if tls12_only {
        ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS12])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
    } else {
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
    };

    let mut config = builder
        .with_no_client_auth()
        .with_single_cert(vec![cert], private_key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    // Advertise TDS 8.0 ALPN for strict TLS-first clients (ODBC 18 / SqlClient 5+
    // / mssql-jdbc Encrypt=Strict). TDS 7.x clients do not send ALPN.
    if !tls12_only {
        config.alpn_protocols = vec![b"tds/8.0".to_vec()];
    }

    // TDS wraps TLS records in PRELOGIN packets only during the initial
    // handshake. TLS 1.3 session tickets are sent *after* the handshake:
    // rustls would emit these before the transport switches to raw TLS,
    // confusing clients that have already left the TDS PRELOGIN framing.
    // We do not need session resumption for this standalone test server.
    config.send_tls13_tickets = 0;

    Ok(config)
}
