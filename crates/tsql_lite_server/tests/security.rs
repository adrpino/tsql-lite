use std::time::Duration;

use tsql_lite_core::Database;
use tsql_lite_server::tds::packet::{self, TABULAR_RESULT, TDS7_PRELOGIN};
use tsql_lite_server::tds::prelogin::{
    build_prelogin_response, parse_prelogin, ENCRYPT_NOT_SUP, ENCRYPT_OFF,
};
use tsql_lite_server::{Credentials, ServerConfig, TdsServer};
use tiberius::{Client, Config, EncryptionLevel};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncWriteCompatExt;

mod common;
use common::*;

#[tokio::test]
async fn test_auth_reject() {
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: Some(Credentials {
            user: "admin".to_string(),
            password: "secret".to_string(),
        }),
        database: "master".to_string(),
        packet_size: 4096,
        tls_enabled: false,
        tls_cert_path: None,
        tls_key_path: None,
        pool_min_size: 1,
        pool_max_size: 50,
        pool_idle_timeout_secs: 300,
        data_dir: None,
        sql_version: tsql_lite_core::SqlServerVersion::default(),
    };

    let mut server = TdsServer::new_with_database(Database::new(), config);
    let addr = server.bind().await.unwrap();
    let port = addr.port();

    tokio::spawn(async move {
        server.run().await.unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let mut tds_config = Config::new();
    tds_config.host("127.0.0.1");
    tds_config.port(port);
    tds_config.trust_cert();
    tds_config.encryption(tiberius::EncryptionLevel::NotSupported);
    tds_config.authentication(tiberius::AuthMethod::sql_server("wrong", "creds"));

    let tcp = TcpStream::connect(tds_config.get_addr())
        .await
        .expect("Failed to connect");
    tcp.set_nodelay(true).unwrap();

    let result = Client::connect(tds_config, tcp.compat_write()).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn test_auth_accept() {
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: Some(Credentials {
            user: "admin".to_string(),
            password: "secret".to_string(),
        }),
        database: "master".to_string(),
        packet_size: 4096,
        tls_enabled: false,
        tls_cert_path: None,
        tls_key_path: None,
        pool_min_size: 1,
        pool_max_size: 50,
        pool_idle_timeout_secs: 300,
        data_dir: None,
        sql_version: tsql_lite_core::SqlServerVersion::default(),
    };

    let mut server = TdsServer::new_with_database(Database::new(), config);
    let addr = server.bind().await.unwrap();
    let port = addr.port();

    tokio::spawn(async move {
        server.run().await.unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let mut tds_config = Config::new();
    tds_config.host("127.0.0.1");
    tds_config.port(port);
    tds_config.trust_cert();
    tds_config.encryption(tiberius::EncryptionLevel::NotSupported);
    tds_config.authentication(tiberius::AuthMethod::sql_server("admin", "secret"));

    let tcp = TcpStream::connect(tds_config.get_addr())
        .await
        .expect("Failed to connect");
    tcp.set_nodelay(true).unwrap();

    let mut client = Client::connect(tds_config, tcp.compat_write())
        .await
        .expect("Should connect with correct creds");

    let (_, rows) = query_sql(&mut client, "SELECT 99 as val").await;
    assert_eq!(rows[0][0], "99");
}

fn temp_cert_paths(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let cert = dir.join(format!("tsql_lite_test_{}_{}.crt", tag, pid));
    let key = dir.join(format!("tsql_lite_test_{}_{}.key", tag, pid));
    tsql_lite_server::tls::generate_self_signed_cert(cert.to_str().unwrap(), key.to_str().unwrap())
        .expect("generate self-signed cert");
    (cert, key)
}

#[tokio::test]
async fn test_no_tls_replies_encrypt_not_sup_for_client_encrypt_off() {
    let port = start_server().await;

    let mut tcp = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("Failed to connect");
    tcp.set_nodelay(true).unwrap();

    // Send a standard MS-TDS PRELOGIN packet advertising ENCRYPT_OFF (0x00).
    let req = build_prelogin_response(ENCRYPT_OFF);
    packet::write_packet(&mut tcp, TDS7_PRELOGIN, &req)
        .await
        .expect("Failed to write PRELOGIN");
    tcp.flush().await.expect("Failed to flush PRELOGIN");

    let (header, resp) =
        tokio::time::timeout(Duration::from_secs(5), packet::read_message(&mut tcp))
            .await
            .expect("Timed out reading PRELOGIN response")
            .expect("Failed to read PRELOGIN response");

    assert_eq!(
        header.packet_type, TABULAR_RESULT,
        "PRELOGIN response packet type should be TABULAR_RESULT (0x04)"
    );
    let parsed = parse_prelogin(&resp).expect("Failed to parse PRELOGIN response");
    assert_eq!(
        parsed.encryption, ENCRYPT_NOT_SUP,
        "no-TLS server must reply ENCRYPT_NOT_SUP (0x02) when client sends ENCRYPT_OFF (0x00)"
    );
}

#[tokio::test]
async fn test_no_tls_rejects_encryption_required() {
    let port = start_server().await;

    let mut tds_config = Config::new();
    tds_config.host("127.0.0.1");
    tds_config.port(port);
    tds_config.trust_cert();
    tds_config.encryption(EncryptionLevel::Required);

    let tcp = TcpStream::connect(tds_config.get_addr())
        .await
        .expect("Failed to connect");
    tcp.set_nodelay(true).unwrap();

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        Client::connect(tds_config, tcp.compat_write()),
    )
    .await
    .expect("Handshake should fail fast, not time out");
    assert!(
        res.is_err(),
        "no-TLS server must reject EncryptionLevel::Required"
    );
}

#[tokio::test]
async fn test_tls_required_handshake_and_query() {
    let (cert, key) = temp_cert_paths("tls_req");
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: None,
        database: "master".to_string(),
        packet_size: 4096,
        tls_enabled: true,
        tls_cert_path: Some(cert.to_string_lossy().to_string()),
        tls_key_path: Some(key.to_string_lossy().to_string()),
        pool_min_size: 1,
        pool_max_size: 50,
        pool_idle_timeout_secs: 300,
        data_dir: None,
        sql_version: tsql_lite_core::SqlServerVersion::default(),
    };

    let port = start_server_with_config(config).await;

    let mut tds_config = Config::new();
    tds_config.host("127.0.0.1");
    tds_config.port(port);
    tds_config.trust_cert();
    tds_config.encryption(EncryptionLevel::Required);

    let tcp = TcpStream::connect(tds_config.get_addr())
        .await
        .expect("Failed to connect");
    tcp.set_nodelay(true).unwrap();

    let connect_res = tokio::time::timeout(
        Duration::from_secs(5),
        Client::connect(tds_config, tcp.compat_write()),
    )
    .await;

    let _ = std::fs::remove_file(&cert);
    let _ = std::fs::remove_file(&key);

    let mut client = connect_res
        .expect("TLS handshake timed out for EncryptionLevel::Required")
        .expect("TLS server should complete handshake for EncryptionLevel::Required");

    let (_, rows) = query_sql(&mut client, "SELECT 42 AS val").await;
    assert_eq!(rows[0][0], "42");
}

#[tokio::test]
async fn test_tls_enabled_accepts_encryption_off() {
    let (cert, key) = temp_cert_paths("tls_off");
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: None,
        database: "master".to_string(),
        packet_size: 4096,
        tls_enabled: true,
        tls_cert_path: Some(cert.to_string_lossy().to_string()),
        tls_key_path: Some(key.to_string_lossy().to_string()),
        pool_min_size: 1,
        pool_max_size: 50,
        pool_idle_timeout_secs: 300,
        data_dir: None,
        sql_version: tsql_lite_core::SqlServerVersion::default(),
    };

    let port = start_server_with_config(config).await;

    let mut tds_config = Config::new();
    tds_config.host("127.0.0.1");
    tds_config.port(port);
    tds_config.trust_cert();
    tds_config.encryption(EncryptionLevel::Off);

    let tcp = TcpStream::connect(tds_config.get_addr())
        .await
        .expect("Failed to connect");
    tcp.set_nodelay(true).unwrap();

    let connect_res = tokio::time::timeout(
        Duration::from_secs(5),
        Client::connect(tds_config, tcp.compat_write()),
    )
    .await;

    let _ = std::fs::remove_file(&cert);
    let _ = std::fs::remove_file(&key);

    let mut client = connect_res
        .expect("TLS handshake timed out for EncryptionLevel::Off")
        .expect("TLS server should negotiate encryption for EncryptionLevel::Off");

    let (_, rows) = query_sql(&mut client, "SELECT 42 AS val").await;
    assert_eq!(rows[0][0], "42");
}

#[tokio::test]
async fn test_large_nvarchar_max_for_json_streams_without_truncation() {
    let port = start_server().await;
    let mut client = connect(port).await;

    exec_sql(
        &mut client,
        "CREATE TABLE dbo.LargePayload (id INT NOT NULL PRIMARY KEY, body NVARCHAR(200));",
    )
    .await;

    // Insert 200 rows via SQL_BATCH so FOR JSON PATH exceeds 15,000 characters
    // (far above legacy 2,048 chars / 4,096 bytes TEXTSIZE).
    let mut insert = String::from("INSERT INTO dbo.LargePayload (id, body) VALUES ");
    for i in 1..=200 {
        if i > 1 {
            insert.push(',');
        }
        insert.push_str(&format!(
            "({i}, N'payload_item_{i:04}_abcdefghijklmnopqrstuvwxyz_0123456789')"
        ));
    }
    client
        .simple_query(&insert)
        .await
        .expect("insert batch failed")
        .into_results()
        .await
        .expect("insert results failed");

    let rows = client
        .simple_query("SELECT id, body FROM dbo.LargePayload ORDER BY id FOR JSON PATH")
        .await
        .expect("FOR JSON query failed")
        .into_first_result()
        .await
        .expect("FOR JSON result failed");
    assert_eq!(rows.len(), 1);
    let json_text = rows[0].get::<&str, _>(0).expect("JSON string column");
    assert!(
        json_text.len() > 15_000,
        "expected > 15,000 chars JSON payload, got {} chars",
        json_text.len()
    );
    let parsed: serde_json::Value = serde_json::from_str(json_text)
        .expect("large FOR JSON payload must parse without truncation");
    let arr = parsed.as_array().expect("JSON array");
    assert_eq!(arr.len(), 200);
    assert_eq!(arr[0]["id"], 1);
    assert_eq!(arr[199]["id"], 200);
}

#[tokio::test]
async fn test_auth_reject_returns_sql_error_18456() {
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: Some(Credentials {
            user: "admin".to_string(),
            password: "secret".to_string(),
        }),
        database: "master".to_string(),
        packet_size: 4096,
        tls_enabled: false,
        tls_cert_path: None,
        tls_key_path: None,
        pool_min_size: 1,
        pool_max_size: 50,
        pool_idle_timeout_secs: 300,
        data_dir: None,
        sql_version: tsql_lite_core::SqlServerVersion::default(),
    };

    let mut server = TdsServer::new_with_database(Database::new(), config);
    let port = server.bind().await.unwrap().port();
    tokio::spawn(async move {
        server.run().await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut tds_config = Config::new();
    tds_config.host("127.0.0.1");
    tds_config.port(port);
    tds_config.trust_cert();
    tds_config.encryption(EncryptionLevel::NotSupported);
    tds_config.authentication(tiberius::AuthMethod::sql_server("admin", "wrong"));

    let tcp = TcpStream::connect(tds_config.get_addr()).await.unwrap();
    tcp.set_nodelay(true).unwrap();

    let err = Client::connect(tds_config, tcp.compat_write())
        .await
        .expect_err("wrong password must fail");
    match err {
        tiberius::error::Error::Server(token_err) => {
            assert_eq!(token_err.code(), 18456);
            assert_eq!(token_err.class(), 14);
        }
        other => panic!("expected TDS Server error 18456, got {:?}", other),
    }
}

#[test]
fn test_envchange_collation_and_loginack_odbc18_wire_format() {
    use tsql_lite_server::tds::packet::PacketBuilder;
    use tsql_lite_server::tds::tokens;

    let mut b = PacketBuilder::new();
    tokens::write_envchange_collation(&mut b);
    let bytes = b.as_bytes();
    assert_eq!(bytes[0], tokens::ENVCHANGE_TOKEN);
    // len = 1 (type) + 1 (new_len) + 5 (new) + 1 (old_len) = 8
    assert_eq!(u16::from_le_bytes([bytes[1], bytes[2]]), 8);
    assert_eq!(bytes[3], tokens::ENVCHANGE_COLLATION);
    assert_eq!(bytes[4], 5);
    assert_eq!(&bytes[5..10], &[0x09, 0x04, 0xD0, 0x00, 0x34]);
    assert_eq!(bytes[10], 0); // empty OldValue required by ODBC Driver 18

    let mut ack = PacketBuilder::new();
    tokens::write_loginack(&mut ack, 0x74000004);
    let ack_bytes = ack.as_bytes();
    assert_eq!(ack_bytes[0], tokens::LOGINACK_TOKEN);
    // BuildNum at tail must be big-endian matching default Sql2022 (16.0.1000 = 0x03E8).
    let tail = &ack_bytes[ack_bytes.len() - 4..];
    assert_eq!(tail, &[16, 0, 0x03, 0xE8]);

    // Verify PRELOGIN and LOGINACK version bytes across Sql2019 / Sql2022 / Sql2025.
    for (ver, maj, bld_hi, bld_lo) in [
        (tsql_lite_core::SqlServerVersion::Sql2019, 15u8, 0x07u8, 0xD0u8),
        (tsql_lite_core::SqlServerVersion::Sql2022, 16u8, 0x03u8, 0xE8u8),
        (tsql_lite_core::SqlServerVersion::Sql2025, 17u8, 0x03u8, 0xE8u8),
    ] {
        let mut ver_ack = PacketBuilder::new();
        tokens::write_loginack_for_version(&mut ver_ack, 0x74000004, ver);
        let ver_ack_bytes = ver_ack.as_bytes();
        assert_eq!(
            &ver_ack_bytes[ver_ack_bytes.len() - 4..],
            &[maj, 0, bld_hi, bld_lo]
        );

        let pre = tsql_lite_server::tds::prelogin::build_prelogin_response_for_version(
            ENCRYPT_OFF,
            false,
            ver,
        );
        let ver_off = u16::from_be_bytes([pre[1], pre[2]]) as usize;
        assert_eq!(&pre[ver_off..ver_off + 6], &[maj, 0, bld_hi, bld_lo, 0, 0]);
    }
}

#[tokio::test]
async fn test_mars_over_tls_roundtrip_emits_atomic_smp_record() {
    use std::sync::Arc;
    use tsql_lite_server::tds::packet::{PacketHeader, SQL_BATCH, TDS7_LOGIN};
    use tsql_lite_server::tds::prelogin::{build_prelogin_response_with_mars, ENCRYPT_ON};
    use tsql_lite_server::tds::smp::{
        read_smp_frame, write_smp_frame, SmpHeader, SMP_ACK, SMP_DATA, SMP_HEADER_SIZE, SMP_SYN,
    };

    #[derive(Debug)]
    struct AcceptAnyCert;
    impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    let (cert, key) = temp_cert_paths("mars_tls");
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: None,
        database: "master".to_string(),
        packet_size: 4096,
        tls_enabled: true,
        tls_cert_path: Some(cert.to_string_lossy().to_string()),
        tls_key_path: Some(key.to_string_lossy().to_string()),
        pool_min_size: 1,
        pool_max_size: 50,
        pool_idle_timeout_secs: 300,
        data_dir: None,
        sql_version: tsql_lite_core::SqlServerVersion::default(),
    };
    let port = start_server_with_config(config).await;

    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.set_nodelay(true).unwrap();

    // 1. PRELOGIN requesting ENCRYPT_ON + MARS=1.
    let prelogin = build_prelogin_response_with_mars(ENCRYPT_ON, true);
    packet::write_packet(&mut tcp, TDS7_PRELOGIN, &prelogin)
        .await
        .unwrap();
    let (_, prelogin_resp) = packet::read_message(&mut tcp).await.unwrap();
    let parsed = parse_prelogin(&prelogin_resp).unwrap();
    assert_eq!(parsed.encryption, tsql_lite_server::tds::prelogin::ENCRYPT_ON);
    assert_eq!(parsed.mars, Some(0x01));

    // 2. TLS handshake wrapped in TDS 0x12 packets (same TdsTlsIo adapter the server uses).
    let raw_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tds_io = tsql_lite_server::tds_tls_io::TdsTlsIo::new(tcp, raw_mode.clone());
    let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut tls = tokio::time::timeout(Duration::from_secs(5), connector.connect(server_name, tds_io))
        .await
        .expect("MARS+TLS handshake timed out")
        .expect("MARS+TLS handshake failed");
    raw_mode.store(true, std::sync::atomic::Ordering::Release);

    let _ = std::fs::remove_file(&cert);
    let _ = std::fs::remove_file(&key);

    // 3. LOGIN7 over TLS.
    let mut login = vec![0u8; 94];
    login[0..4].copy_from_slice(&94u32.to_le_bytes());
    login[4..8].copy_from_slice(&0x7400_0004u32.to_le_bytes());
    login[8..12].copy_from_slice(&4096u32.to_le_bytes());
    packet::write_packet(&mut tls, TDS7_LOGIN, &login).await.unwrap();
    let (_, login_resp) = packet::read_message(&mut tls).await.unwrap();
    assert!(login_resp.contains(&tsql_lite_server::tds::tokens::LOGINACK_TOKEN));

    // 4. SMP_SYN -> SMP_ACK.
    let syn = SmpHeader {
        flags: SMP_SYN,
        sid: 1,
        length: SMP_HEADER_SIZE as u32,
        seqnum: 0,
        wndw: 4,
    };
    write_smp_frame(&mut tls, syn, &[]).await.unwrap();
    let (ack, _) = read_smp_frame(&mut tls).await.unwrap();
    assert_eq!(ack.flags, SMP_ACK);

    // 5. SMP_DATA wrapping SQL_BATCH `SELECT 42`.
    let sql = "SELECT 42";
    let mut batch = Vec::new();
    batch.extend_from_slice(&4u32.to_le_bytes()); // ALL_HEADERS
    for u in sql.encode_utf16() {
        batch.extend_from_slice(&u.to_le_bytes());
    }
    let tds_hdr = PacketHeader::new(SQL_BATCH, (8 + batch.len()) as u16).to_bytes();
    let mut tds_pkt = tds_hdr.to_vec();
    tds_pkt.extend_from_slice(&batch);

    let data_hdr = SmpHeader {
        flags: SMP_DATA,
        sid: 1,
        length: (SMP_HEADER_SIZE + tds_pkt.len()) as u32,
        seqnum: 1,
        wndw: 4,
    };
    write_smp_frame(&mut tls, data_hdr, &tds_pkt).await.unwrap();

    // Verify we receive a complete SMP_DATA frame over TLS.
    let (resp_hdr, resp_payload) = tokio::time::timeout(Duration::from_secs(5), read_smp_frame(&mut tls))
        .await
        .expect("timed out reading MARS+TLS SMP_DATA response")
        .expect("failed reading MARS+TLS SMP_DATA response");
    assert_eq!(resp_hdr.flags, SMP_DATA);
    assert_eq!(resp_hdr.sid, 1);
    assert_eq!(resp_hdr.length as usize, SMP_HEADER_SIZE + resp_payload.len());
    assert!(resp_payload.len() > 8);
    assert_eq!(resp_payload[0], TABULAR_RESULT);
    assert!(resp_payload.contains(&tsql_lite_server::tds::tokens::COLMETADATA_TOKEN));
    assert!(resp_payload.contains(&tsql_lite_server::tds::tokens::ROW_TOKEN));
    assert!(!resp_payload.contains(&tsql_lite_server::tds::tokens::ERROR_TOKEN));
}

#[tokio::test]
async fn test_tds80_strict_tls_before_prelogin_with_alpn() {
    use std::sync::Arc;
    use tsql_lite_server::tds::packet::{SQL_BATCH, TDS7_LOGIN};
    use tsql_lite_server::tds::prelogin::{build_prelogin_response_with_mars, ENCRYPT_OFF};

    #[derive(Debug)]
    struct AcceptAnyCert;
    impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    let (cert, key) = temp_cert_paths("tds80_strict");
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: None,
        database: "master".to_string(),
        packet_size: 4096,
        tls_enabled: true,
        tls_cert_path: Some(cert.to_string_lossy().to_string()),
        tls_key_path: Some(key.to_string_lossy().to_string()),
        pool_min_size: 1,
        pool_max_size: 50,
        pool_idle_timeout_secs: 300,
        data_dir: None,
        sql_version: tsql_lite_core::SqlServerVersion::default(),
    };
    let port = start_server_with_config(config).await;

    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.set_nodelay(true).unwrap();

    // TDS 8.0 Encrypt=Strict: raw TLS handshake with ALPN "tds/8.0" BEFORE PRELOGIN.
    let mut tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
    .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"tds/8.0".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut tls = tokio::time::timeout(Duration::from_secs(5), connector.connect(server_name, tcp))
        .await
        .expect("TDS 8.0 TLS handshake timed out")
        .expect("TDS 8.0 TLS handshake failed");

    let _ = std::fs::remove_file(&cert);
    let _ = std::fs::remove_file(&key);

    assert_eq!(
        tls.get_ref().1.alpn_protocol(),
        Some(b"tds/8.0".as_slice()),
        "server must negotiate ALPN tds/8.0 for TDS 8.0 strict clients"
    );

    // PRELOGIN now runs INSIDE TLS; server must NOT attempt a second TLS handshake.
    let prelogin = build_prelogin_response_with_mars(ENCRYPT_OFF, false);
    packet::write_packet(&mut tls, TDS7_PRELOGIN, &prelogin)
        .await
        .unwrap();
    let (_, prelogin_resp) = packet::read_message(&mut tls).await.unwrap();
    let parsed = parse_prelogin(&prelogin_resp).unwrap();
    assert_eq!(parsed.encryption, tsql_lite_server::tds::prelogin::ENCRYPT_ON);

    // LOGIN7 inside the same TLS stream.
    let mut login = vec![0u8; 94];
    login[0..4].copy_from_slice(&94u32.to_le_bytes());
    login[4..8].copy_from_slice(&0x7400_0004u32.to_le_bytes());
    login[8..12].copy_from_slice(&4096u32.to_le_bytes());
    packet::write_packet(&mut tls, TDS7_LOGIN, &login)
        .await
        .unwrap();
    let (_, login_resp) = packet::read_message(&mut tls).await.unwrap();
    assert!(login_resp.contains(&tsql_lite_server::tds::tokens::LOGINACK_TOKEN));

    // SQL_BATCH inside the same TLS stream.
    let sql = "SELECT 42";
    let mut batch = Vec::new();
    batch.extend_from_slice(&4u32.to_le_bytes());
    for u in sql.encode_utf16() {
        batch.extend_from_slice(&u.to_le_bytes());
    }
    packet::write_packet(&mut tls, SQL_BATCH, &batch)
        .await
        .unwrap();
    let (_, resp) = packet::read_message(&mut tls).await.unwrap();
    assert!(resp.contains(&tsql_lite_server::tds::tokens::COLMETADATA_TOKEN));
    assert!(resp.contains(&tsql_lite_server::tds::tokens::ROW_TOKEN));
    assert!(!resp.contains(&tsql_lite_server::tds::tokens::ERROR_TOKEN));
}

#[tokio::test]
async fn test_tds80_strict_tls_rejected_cleanly_when_server_tls_disabled() {
    let port = start_server().await;
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.set_nodelay(true).unwrap();

    // Send a minimal TLS ClientHello lead byte (0x16).
    tcp.write_all(&[0x16, 0x03, 0x01, 0x00, 0x05, 0x01, 0x00, 0x00, 0x01, 0x00])
        .await
        .unwrap();
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::io::AsyncReadExt::read(&mut tcp, &mut buf),
    )
    .await
    .expect("server must close cleanly instead of hanging on 0x16 when TLS is disabled")
    .unwrap_or(0);
    assert_eq!(n, 0, "no-TLS server should drop TDS 8.0 strict ClientHello cleanly");
}

#[tokio::test]
async fn test_malformed_tds_packet_length_under_8_closes_connection_without_crash() {
    let port = start_server().await;

    let mut bad = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    bad.set_nodelay(true).unwrap();
    // Matches SQL Server Error 17836 probe: type=0x12, status=0x01, length=4 (< 8).
    bad.write_all(&[0x12, 0x01, 0x00, 0x04, 0x00, 0x00, 0x01, 0x00])
        .await
        .unwrap();
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::io::AsyncReadExt::read(&mut bad, &mut buf),
    )
    .await
    .expect("server must close malformed connection cleanly")
    .unwrap_or(0);
    assert_eq!(n, 0);

    // Server must remain healthy for subsequent legitimate connections.
    let mut client = connect(port).await;
    let (_, rows) = query_sql(&mut client, "SELECT 1 AS still_alive").await;
    assert_eq!(rows[0][0], "1");
}
