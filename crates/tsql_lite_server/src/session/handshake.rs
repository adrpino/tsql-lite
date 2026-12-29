use super::PreparedStatement;
use super::{AsyncReadWrite, TdsSession};
use crate::pool::CheckoutError;
use crate::tds::batch::build_error_response;
use crate::tds::bulk::parse_bulk_load_data;
use crate::tds::login::parse_login7;
use crate::tds::packet::{
    self, PacketBuilder, ATTENTION, BULK_LOAD, RPC, SQL_BATCH, TABULAR_RESULT, TDS7_LOGIN,
    TDS7_PRELOGIN, TRANSACTION_MANAGER,
};
use crate::tds::prelogin::{
    build_prelogin_response_for_version, parse_prelogin, ENCRYPT_NOT_SUP, ENCRYPT_OFF, ENCRYPT_ON,
    ENCRYPT_REQUIRED,
};
use crate::tds::rpc::{
    append_output_sentinel, build_param_preamble_with_decls, build_param_preamble_with_outputs,
    build_stored_proc_exec_with_outputs,
};
use crate::tds::rpc::{parse_param_decl, parse_rpc, CatalogProc, CursorOp, RpcRequest};
use crate::tds::smp::{self, SmpMultiplexer, SMP_ACK, SMP_DATA, SMP_FIN, SMP_SYN};
use crate::tds::tokens;
use crate::tds_tls_io::TdsTlsIo;
use crate::tls;
use tsql_lite_core::error::DbError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let ab = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= (ab ^ bb) as usize;
    }
    std::hint::black_box(diff) == 0
}

/// Negotiates the `[MS-TDS] §2.2.6.5` PRELOGIN encryption byte and whether the
/// connection upgrades to full-session TLS immediately after PRELOGIN.
///
/// When TLS is disabled, the server must reply `ENCRYPT_NOT_SUP` (never
/// `ENCRYPT_OFF`, which instructs clients to still initiate a login-only TLS
/// handshake). When TLS is enabled, `ENCRYPT_OFF`/`ENCRYPT_ON`/`ENCRYPT_REQUIRED`
/// negotiate full-session TLS (`ENCRYPT_ON`), while `ENCRYPT_NOT_SUP` stays
/// plaintext.
fn negotiate_prelogin_encryption(tls_enabled: bool, client_encryption: u8) -> (u8, bool) {
    if !tls_enabled {
        return (ENCRYPT_NOT_SUP, false);
    }
    match client_encryption {
        ENCRYPT_NOT_SUP => (ENCRYPT_NOT_SUP, false),
        ENCRYPT_OFF | ENCRYPT_ON | ENCRYPT_REQUIRED => (ENCRYPT_ON, true),
        _ => (ENCRYPT_ON, true),
    }
}

/// Negotiates the `[MS-TDS] §2.2.7.14` `LOGINACK` TDS version.
///
/// Echoes supported TDS 7.x client versions (`<= 7.4`) so older clients such as
/// SQL Server Native Client 10.0 (TDS 7.3) and legacy `SQLSRV32.dll` (TDS 7.1)
/// do not reject a hardcoded TDS 7.4 response.
fn negotiate_loginack_tds_version(client_tds_version: u32) -> u32 {
    const TDS_70: u32 = 0x7000_0000;
    const TDS_71: u32 = 0x7100_0001;
    const TDS_74: u32 = 0x7400_0004;
    if client_tds_version == TDS_70 || (TDS_71..=TDS_74).contains(&client_tds_version) {
        client_tds_version
    } else {
        TDS_74
    }
}

/// Decodes a catalog RPC SQL literal parameter (`NULL`, `N'...'`, `'...'`) into
/// an escaped pattern string suitable for embedding in `N'...'`.
fn catalog_like_pattern(
    params: &[crate::tds::rpc::RpcParam],
    positional_index: usize,
    names: &[&str],
) -> String {
    let param = params
        .iter()
        .find(|p| !p.name.is_empty() && names.iter().any(|n| p.name.eq_ignore_ascii_case(n)))
        .or_else(|| params.get(positional_index));
    let Some(param) = param else {
        return "%".to_string();
    };
    let raw = param.value_sql.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("NULL") {
        return "%".to_string();
    }
    let inner = if let Some(rest) = raw
        .strip_prefix("N'")
        .or_else(|| raw.strip_prefix("n'"))
        .and_then(|s| s.strip_suffix('\''))
    {
        rest.replace("''", "'")
    } else if let Some(rest) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        rest.replace("''", "'")
    } else {
        raw.to_string()
    };
    inner.replace('\'', "''")
}

fn build_catalog_sql(proc: CatalogProc, params: &[crate::tds::rpc::RpcParam]) -> String {
    match proc {
        CatalogProc::Tables => {
            let table_name = catalog_like_pattern(params, 0, &["@table_name"]);
            let table_owner = catalog_like_pattern(params, 1, &["@table_owner"]);
            let table_type = catalog_like_pattern(params, 3, &["@table_type"]).to_ascii_uppercase();
            let want_all = table_type == "%";
            let want_tables = want_all || table_type.contains("TABLE");
            let want_views = want_all || table_type.contains("VIEW");
            let mut branches = Vec::new();
            if want_tables {
                branches.push(format!(
                    "SELECT DB_NAME() AS TABLE_QUALIFIER, s.name AS TABLE_OWNER, t.name AS TABLE_NAME, 'TABLE' AS TABLE_TYPE, NULL AS REMARKS FROM sys.tables t JOIN sys.schemas s ON t.schema_id = s.schema_id WHERE t.name LIKE N'{}' AND s.name LIKE N'{}'",
                    table_name, table_owner
                ));
            }
            if want_views {
                branches.push(format!(
                    "SELECT DB_NAME() AS TABLE_QUALIFIER, s.name AS TABLE_OWNER, v.name AS TABLE_NAME, 'VIEW' AS TABLE_TYPE, NULL AS REMARKS FROM sys.views v JOIN sys.schemas s ON v.schema_id = s.schema_id WHERE v.name LIKE N'{}' AND s.name LIKE N'{}'",
                    table_name, table_owner
                ));
            }
            if branches.is_empty() {
                "SELECT DB_NAME() AS TABLE_QUALIFIER, CAST('' AS NVARCHAR(128)) AS TABLE_OWNER, CAST('' AS NVARCHAR(128)) AS TABLE_NAME, CAST('' AS VARCHAR(32)) AS TABLE_TYPE, NULL AS REMARKS WHERE 1 = 0".to_string()
            } else {
                format!("{} ORDER BY TABLE_OWNER, TABLE_NAME", branches.join(" UNION ALL "))
            }
        }
        CatalogProc::Columns => {
            let table_name = catalog_like_pattern(params, 0, &["@table_name"]);
            let table_owner = catalog_like_pattern(params, 1, &["@table_owner"]);
            let column_name = catalog_like_pattern(params, 3, &["@column_name"]);
            format!(
                "SELECT DB_NAME() AS TABLE_QUALIFIER, s.name AS TABLE_OWNER, o.name AS TABLE_NAME, c.name AS COLUMN_NAME, ty.name AS TYPE_NAME, c.system_type_id, c.max_length, c.precision, c.scale, c.is_nullable, c.column_id, c.is_sparse, c.is_column_set, c.is_computed, c.is_identity FROM sys.columns c JOIN sys.objects o ON c.object_id = o.object_id JOIN sys.schemas s ON o.schema_id = s.schema_id JOIN sys.types ty ON c.user_type_id = ty.user_type_id WHERE o.type IN ('U', 'V') AND o.name LIKE N'{}' AND s.name LIKE N'{}' AND c.name LIKE N'{}' ORDER BY TABLE_OWNER, TABLE_NAME, c.column_id",
                table_name, table_owner, column_name
            )
        }
        CatalogProc::SprocColumns => {
            let proc_name = catalog_like_pattern(params, 0, &["@procedure_name"]);
            let proc_owner = catalog_like_pattern(params, 1, &["@procedure_owner"]);
            format!(
                "SELECT DB_NAME() AS PROCEDURE_QUALIFIER, s.name AS PROCEDURE_OWNER, r.name AS PROCEDURE_NAME, p.name AS COLUMN_NAME, p.parameter_id AS ORDINAL_POSITION, ty.name AS TYPE_NAME FROM sys.parameters p JOIN sys.routines r ON p.object_id = r.object_id JOIN sys.schemas s ON r.schema_id = s.schema_id JOIN sys.types ty ON p.user_type_id = ty.user_type_id WHERE r.name LIKE N'{}' AND s.name LIKE N'{}' ORDER BY s.name, r.name, p.parameter_id",
                proc_name, proc_owner
            )
        }
        CatalogProc::PrimaryKeys => {
            let table_name = catalog_like_pattern(params, 0, &["@table_name"]);
            let table_owner = catalog_like_pattern(params, 1, &["@table_owner"]);
            format!(
                "SELECT DB_NAME() AS TABLE_QUALIFIER, s.name AS TABLE_OWNER, t.name AS TABLE_NAME, c.name AS COLUMN_NAME, c.column_id AS KEY_SEQ, pk.name AS PK_NAME FROM sys.columns c JOIN sys.tables t ON c.object_id = t.object_id JOIN sys.schemas s ON t.schema_id = s.schema_id JOIN (SELECT ic.object_id, ic.column_id, i.name FROM sys.index_columns ic JOIN sys.indexes i ON ic.object_id = i.object_id AND ic.index_id = i.index_id WHERE i.is_primary_key = 1) pk ON c.object_id = pk.object_id AND c.column_id = pk.column_id WHERE t.name LIKE N'{}' AND s.name LIKE N'{}' ORDER BY s.name, t.name, c.column_id",
                table_name, table_owner
            )
        }
        CatalogProc::ForeignKeys => {
            let pk_table = catalog_like_pattern(params, 0, &["@pktable_name"]);
            let pk_owner = catalog_like_pattern(params, 1, &["@pktable_owner"]);
            let fk_table = catalog_like_pattern(params, 3, &["@fktable_name"]);
            let fk_owner = catalog_like_pattern(params, 4, &["@fktable_owner"]);
            format!(
                "EXEC sys.sp_fkeys @pktable_name = N'{}', @pktable_owner = N'{}', @fktable_name = N'{}', @fktable_owner = N'{}'",
                pk_table, pk_owner, fk_table, fk_owner
            )
        }
        CatalogProc::Statistics => {
            let table_name = catalog_like_pattern(params, 0, &["@table_name"]);
            let table_owner = catalog_like_pattern(params, 1, &["@table_owner"]);
            format!(
                "EXEC sys.sp_statistics_100 @table_name = N'{}', @table_owner = N'{}'",
                table_name, table_owner
            )
        }
        CatalogProc::TablePrivileges => {
            let table_name = catalog_like_pattern(params, 0, &["@table_name"]);
            let table_owner = catalog_like_pattern(params, 1, &["@table_owner"]);
            format!(
                "EXEC sys.sp_table_privileges @table_name = N'{}', @table_owner = N'{}'",
                table_name, table_owner
            )
        }
        CatalogProc::ColumnPrivileges => {
            let table_name = catalog_like_pattern(params, 0, &["@table_name"]);
            let table_owner = catalog_like_pattern(params, 1, &["@table_owner"]);
            let col_name = catalog_like_pattern(params, 3, &["@column_name"]);
            format!(
                "EXEC sys.sp_column_privileges @table_name = N'{}', @table_owner = N'{}', @column_name = N'{}'",
                table_name, table_owner, col_name
            )
        }
        CatalogProc::StoredProcedures => {
            let sp_name = catalog_like_pattern(params, 0, &["@sp_name"]);
            let sp_owner = catalog_like_pattern(params, 1, &["@sp_owner"]);
            format!(
                "SELECT DB_NAME() AS PROCEDURE_QUALIFIER, s.name AS PROCEDURE_OWNER, p.name AS PROCEDURE_NAME, -1 AS NUM_INPUT_PARAMS, -1 AS NUM_OUTPUT_PARAMS, -1 AS NUM_RESULT_SETS, NULL AS REMARKS, 1 AS PROCEDURE_TYPE FROM sys.procedures p JOIN sys.schemas s ON p.schema_id = s.schema_id WHERE p.name LIKE N'{}' AND s.name LIKE N'{}' ORDER BY s.name, p.name",
                sp_name, sp_owner
            )
        }
        CatalogProc::DataTypeInfo => String::new(),
        CatalogProc::DescribeCursor => String::new(),
    }
}

impl TdsSession {
    async fn resolve_tds7_tls_acceptor(&self) -> Result<Arc<tokio_rustls::TlsAcceptor>, String> {
        if let (Some(cert_path), Some(key_path)) =
            (&self.config.tls_cert_path, &self.config.tls_key_path)
        {
            let tls_config = tls::load_tls12_config(cert_path, key_path)
                .map_err(|e| format!("Failed to load TDS 7.x TLS 1.2 config: {}", e))?;
            Ok(Arc::new(tokio_rustls::TlsAcceptor::from(Arc::new(
                tls_config,
            ))))
        } else {
            self.resolve_tls_acceptor().await
        }
    }

    async fn resolve_tls_acceptor(&self) -> Result<Arc<tokio_rustls::TlsAcceptor>, String> {
        if let Some(cached) = self.tls_acceptor.clone() {
            Ok(cached)
        } else if let (Some(cert_path), Some(key_path)) =
            (&self.config.tls_cert_path, &self.config.tls_key_path)
        {
            let tls_config = tls::load_tls_config(cert_path, key_path)
                .map_err(|e| format!("Failed to load TLS config: {}", e))?;
            Ok(Arc::new(tokio_rustls::TlsAcceptor::from(Arc::new(
                tls_config,
            ))))
        } else {
            Err("TLS enabled but no certificate configured".to_string())
        }
    }

    async fn read_prelogin_login_loop<S: AsyncReadWrite>(
        &mut self,
        stream: &mut S,
        already_encrypted: bool,
    ) -> Result<(Option<(packet::PacketHeader, Vec<u8>)>, bool), String> {
        let mut needs_tls_upgrade = false;
        let mut login_packet = None;

        loop {
            let result: Result<_, std::io::Error> = packet::read_message(stream).await;
            let (header, data) = result.map_err(|e| format!("Handshake read error: {}", e))?;
            crate::session::log_packet(self.connection_id, "handshake", &header, &data);

            if header.packet_type == TDS7_PRELOGIN {
                log::debug!(
                    "[conn={}] PRELOGIN data hex: {:02X?}",
                    self.connection_id,
                    data
                );
                let prelogin = parse_prelogin(&data).map_err(|e| e.to_string())?;
                log::debug!(
                    "[conn={}] PRELOGIN: version={:?}, encryption={}",
                    self.connection_id,
                    prelogin.version,
                    prelogin.encryption
                );

                // In TDS 8.0 (Encrypt=Strict), TLS is already established before PRELOGIN;
                // [MS-TDS] specifies the server ignores the client's encryption byte and
                // must NOT initiate a second TDS-wrapped TLS handshake.
                let (server_encrypt, upgrade_tls) = if already_encrypted {
                    (ENCRYPT_ON, false)
                } else {
                    negotiate_prelogin_encryption(self.config.tls_enabled, prelogin.encryption)
                };
                needs_tls_upgrade = upgrade_tls;
                self.mars_enabled = prelogin.mars == Some(0x01);

                let response = build_prelogin_response_for_version(
                    server_encrypt,
                    self.mars_enabled,
                    self.config.sql_version,
                );
                packet::write_packet(stream, TABULAR_RESULT, &response)
                    .await
                    .map_err(|e| format!("Failed to write PRELOGIN response: {}", e))?;
                stream
                    .flush()
                    .await
                    .map_err(|e| format!("Failed to flush: {}", e))?;
                log::debug!(
                    "[conn={}] Sent PRELOGIN response (encryption={}, strict_tls={})",
                    self.connection_id,
                    server_encrypt,
                    already_encrypted
                );

                if needs_tls_upgrade {
                    break;
                }
            } else if header.packet_type == TDS7_LOGIN {
                crate::session::log_packet(self.connection_id, "login", &header, &data);
                login_packet = Some((header, data));
                break;
            } else {
                return Err(format!(
                    "Expected PRELOGIN or LOGIN7, got 0x{:02X}",
                    header.packet_type
                ));
            }
        }

        Ok((login_packet, needs_tls_upgrade))
    }

    pub async fn handle(mut self, mut stream: TcpStream) -> Result<(), String> {
        log::info!(
            "[conn={}] Starting handshake for incoming connection",
            self.connection_id
        );

        // TDS 8.0 (Encrypt=Strict) starts with a raw TLS ClientHello (record type 0x16)
        // before any TDS PRELOGIN packet.
        let mut first = [0u8; 1];
        match stream.peek(&mut first).await {
            Ok(0) => return Err("Handshake read error: early eof".to_string()),
            Err(e) => return Err(format!("Handshake read error: {}", e)),
            Ok(_) if first[0] == 0x16 => {
                if !self.config.tls_enabled {
                    return Err(
                        "Client initiated TDS 8.0 strict TLS (0x16), but server TLS is disabled"
                            .to_string(),
                    );
                }
                log::info!(
                    "[conn={}] Detected TDS 8.0 strict TLS ClientHello (0x16), upgrading directly",
                    self.connection_id
                );
                let acceptor = self.resolve_tls_acceptor().await?;
                let mut tls_stream = acceptor
                    .accept(stream)
                    .await
                    .map_err(|e| format!("TDS 8.0 TLS handshake failed: {}", e))?;
                let (login_packet, _) = self
                    .read_prelogin_login_loop(&mut tls_stream, true)
                    .await?;
                return self
                    .handle_login_stream(Box::new(tls_stream), login_packet)
                    .await;
            }
            Ok(_) => {}
        }

        let (login_packet, needs_tls_upgrade) =
            self.read_prelogin_login_loop(&mut stream, false).await?;

        self.handle_login(stream, login_packet, needs_tls_upgrade)
            .await
    }

    pub(crate) async fn handle_login(
        self,
        stream: TcpStream,
        login_packet: Option<(packet::PacketHeader, Vec<u8>)>,
        needs_tls_upgrade: bool,
    ) -> Result<(), String> {
        let stream: Box<dyn AsyncReadWrite> = if needs_tls_upgrade {
            log::info!(
                "[conn={}] Client requested TLS, upgrading connection via TDS-wrapped handshake",
                self.connection_id
            );

            let acceptor = self.resolve_tds7_tls_acceptor().await?;

            let raw_mode = Arc::new(AtomicBool::new(false));
            let tds_io = TdsTlsIo::new(stream, raw_mode.clone());

            let tls_stream = acceptor
                .accept(tds_io)
                .await
                .map_err(|e| format!("TLS handshake failed: {}", e))?;

            raw_mode.store(true, Ordering::Release);

            log::info!(
                "[conn={}] TLS handshake completed, switched to raw mode",
                self.connection_id
            );
            Box::new(tls_stream)
        } else {
            Box::new(stream)
        };

        self.handle_login_stream(stream, login_packet).await
    }

    async fn handle_login_stream(
        mut self,
        stream: Box<dyn AsyncReadWrite>,
        login_packet: Option<(packet::PacketHeader, Vec<u8>)>,
    ) -> Result<(), String> {

        let (mut reader, mut writer) = tokio::io::split(stream);

        let login_data = if let Some((_, data)) = login_packet {
            data
        } else {
            let result: Result<_, std::io::Error> = packet::read_message(&mut reader).await;
            let (header, data) = result.map_err(|e| format!("Failed to read LOGIN7: {}", e))?;
            if header.packet_type != TDS7_LOGIN {
                return Err(format!(
                    "Expected LOGIN7 (0x10), got 0x{:02X}",
                    header.packet_type
                ));
            }
            data
        };

        let login = parse_login7(&login_data).map_err(|e| e.to_string())?;
        log::info!(
            "[conn={}] LOGIN7: user={}, database={}, app={}, packet_size={}",
            self.connection_id,
            login.username,
            login.database,
            login.app_name,
            login.packet_size
        );

        if let Some(ref creds) = self.config.auth {
            let user_ok = login.username.eq_ignore_ascii_case(&creds.user);
            let pw_ok = ct_eq_bytes(login.password.as_bytes(), creds.password.as_bytes());
            if !user_ok || !pw_ok {
                log::warn!(
                    "[conn={}] Login rejected for user={} against configured SQL auth",
                    self.connection_id,
                    login.username
                );
                let err = DbError::Custom {
                    class: 14,
                    number: 18456,
                    message: format!("Login failed for user '{}'.", login.username),
                };
                let err_resp = build_error_response(&err);
                let _ = packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data).await;
                return Ok(());
            }
            log::info!(
                "[conn={}] Login accepted for user={}",
                self.connection_id,
                login.username
            );
        } else {
            log::info!(
                "[conn={}] Login accepted with authentication disabled",
                self.connection_id
            );
        }

        let client_packet_size = if login.packet_size > 0 {
            login.packet_size.min(32767) as u16
        } else {
            4096
        };
        // Server frames outbound TABULAR_RESULT packets at 4096 bytes; report the
        // actual 4096-byte packet size via ENVCHANGE so drivers size their buffers
        // identically to our wire chunks.
        self.packet_size = 4096;
        if !login.database.is_empty() {
            self.database = login.database.clone();
            self.initial_database = login.database.clone();
        }

        let session_id = match self.session_pool.checkout(self.db.as_ref()) {
            Ok(sid) => sid,
            Err(CheckoutError::Exhausted) => {
                let err = DbError::Execution("session pool exhausted".to_string());
                let err_resp = build_error_response(&err);
                let _ = packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data).await;
                return Ok(());
            }
        };

        // Match SQL Server's default session behavior (wait on locks instead of NOWAIT).
        let _ = self
            .db
            .execute_session_batch_sql(session_id, "SET LOCK_TIMEOUT -1");

        if !login.database.is_empty() && !login.database.eq_ignore_ascii_case(&self.config.database)
        {
            let escaped = login.database.replace('\'', "''");
            let probe = format!("SELECT DB_ID(N'{}')", escaped);
            let exists = self
                .db
                .execute_session_batch_sql(session_id, &probe)
                .ok()
                .flatten()
                .and_then(|qr| qr.rows.first().and_then(|r| r.first()).cloned())
                .map(|v| !v.is_null())
                .unwrap_or(false);
            if !exists {
                self.session_pool.checkin(self.db.as_ref(), session_id);
                let err = DbError::Custom {
                    class: 11,
                    number: 4060,
                    message: format!(
                        "Cannot open database \"{}\" requested by the login. The login failed.",
                        login.database
                    ),
                };
                let err_resp = build_error_response(&err);
                let _ = packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data).await;
                return Ok(());
            }
        }

        self.session_id = Some(session_id);
        if let Some(flag) = self.db.session_cancel_flag(session_id) {
            self.cancel_flag = flag;
        }

        // Map the single static ServerConfig::auth credential (or empty username) to `dbo`
        // so server-level admin logins retain access while core security fails closed for
        // unmapped database principals.
        let session_user = if login.username.is_empty()
            || (self.config.auth.is_some()
                && !login.username.eq_ignore_ascii_case("sa")
                && !login.username.eq_ignore_ascii_case("dbo"))
        {
            Some("dbo".to_string())
        } else {
            Some(login.username.clone())
        };
        if let Err(e) = self.db.set_session_metadata(
            session_id,
            session_user,
            Some(login.app_name.clone()),
            Some(login.hostname.clone()),
            Some(self.database.clone()),
        ) {
            log::error!(
                "[conn={}] Failed to set session metadata: {}",
                self.connection_id,
                e
            );
        }

        let mut b = PacketBuilder::with_capacity(512);
        tokens::write_envchange_packet_size(&mut b, self.packet_size, client_packet_size);
        tokens::write_envchange_database(&mut b, &self.database, "master");
        tokens::write_envchange_language(&mut b, "us_english", "");
        tokens::write_envchange_collation(&mut b);
        let loginack_tds_version = negotiate_loginack_tds_version(login.tds_version);
        tokens::write_loginack_for_version(&mut b, loginack_tds_version, self.config.sql_version);
        tokens::write_info(
            &mut b,
            5701,
            2,
            0,
            &format!("Changed database context to '{}'.", self.database),
            "localhost",
            "",
            1,
        );
        tokens::write_info(
            &mut b,
            5703,
            1,
            0,
            "Changed language setting to us_english.",
            "localhost",
            "",
            1,
        );
        tokens::write_done(&mut b, tokens::DONE_FINAL, 0, 0);

        if let Err(e) = packet::write_packet(&mut writer, TABULAR_RESULT, b.as_bytes()).await {
            self.session_pool.checkin(self.db.as_ref(), session_id);
            return Err(format!("Failed to write LOGINACK: {}", e));
        }
        log::debug!("[conn={}] Sent LOGINACK response", self.connection_id);

        if self.mars_enabled {
            let mut mux = SmpMultiplexer::new();
            loop {
                match smp::read_smp_frame(&mut reader).await {
                    Ok((smp_hdr, payload)) => match smp_hdr.flags {
                        SMP_SYN => {
                            let ack = mux.on_syn(smp_hdr);
                            if smp::write_smp_frame(&mut writer, ack, &[]).await.is_err() {
                                break;
                            }
                        }
                        SMP_FIN => {
                            let fin = mux.on_fin(smp_hdr);
                            let _ = smp::write_smp_frame(&mut writer, fin, &[]).await;
                        }
                        SMP_ACK => {
                            for (out_hdr, out_pkt) in mux.on_ack(smp_hdr) {
                                if smp::write_smp_frame(&mut writer, out_hdr, &out_pkt)
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        SMP_DATA => match mux.on_data(smp_hdr, &payload) {
                            Ok((Some((header, data)), _)) => {
                                let mut resp_buf: Vec<u8> = Vec::new();
                                if let Err(e) =
                                    self.dispatch_tds_message(header, data, &mut resp_buf).await
                                {
                                    log::error!(
                                        "[conn={}] MARS dispatch error: {}",
                                        self.connection_id,
                                        e
                                    );
                                    break;
                                }
                                for (out_hdr, out_pkt) in
                                    mux.enqueue_response(smp_hdr.sid, &resp_buf)
                                {
                                    if smp::write_smp_frame(&mut writer, out_hdr, &out_pkt)
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                            Ok((None, Some(ack))) => {
                                if smp::write_smp_frame(&mut writer, ack, &[]).await.is_err() {
                                    break;
                                }
                            }
                            Ok((None, None)) => {}
                            Err(e) => {
                                log::error!("[conn={}] SMP DATA error: {}", self.connection_id, e);
                                break;
                            }
                        },
                        other => {
                            log::warn!(
                                "[conn={}] Unsupported SMP flags 0x{:02X}",
                                self.connection_id,
                                other
                            );
                        }
                    },
                    Err(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        log::debug!("[conn={}] MARS client disconnected", self.connection_id);
                        break;
                    }
                    Err(e) => {
                        log::error!("[conn={}] MARS read error: {}", self.connection_id, e);
                        break;
                    }
                }
            }
        } else {
            let conn_id = self.connection_id;
            let cancel_flag = self.cancel_flag.clone();
            let mut queued_packet: Option<(packet::PacketHeader, Vec<u8>)> = None;

            loop {
                let next_msg = if let Some(pkt) = queued_packet.take() {
                    Ok(pkt)
                } else {
                    packet::read_message(&mut reader).await
                };

                match next_msg {
                    Ok((header, data)) => {
                        let mut resp_buf: Vec<u8> = Vec::new();
                        let mut attn_received = false;
                        {
                            let mut dispatch_fut = std::pin::pin!(self.dispatch_tds_message(
                                header,
                                data,
                                &mut resp_buf
                            ));
                            tokio::select! {
                                res = &mut dispatch_fut => {
                                    if let Err(e) = res {
                                        log::error!("[conn={}] Dispatch error: {}", conn_id, e);
                                        break;
                                    }
                                }
                                read_res = packet::read_message(&mut reader) => {
                                    match read_res {
                                        Ok((in_hdr, _in_data)) if in_hdr.packet_type == ATTENTION => {
                                            attn_received = true;
                                            cancel_flag.store(true, Ordering::SeqCst);
                                            let _ = dispatch_fut.await;
                                            cancel_flag.store(false, Ordering::SeqCst);
                                        }
                                        Ok(other_pkt) => {
                                            queued_packet = Some(other_pkt);
                                            if let Err(e) = dispatch_fut.await {
                                                log::error!("[conn={}] Dispatch error: {}", conn_id, e);
                                                break;
                                            }
                                        }
                                        Err(_) => {
                                            cancel_flag.store(true, Ordering::SeqCst);
                                            let _ = dispatch_fut.await;
                                            break;
                                        }
                                    }
                                }
                            }
                        }

                        if attn_received {
                            let mut attn = PacketBuilder::new();
                            tokens::write_done(&mut attn, tokens::DONE_ATTN, 0, 0);
                            if packet::write_packet(&mut writer, TABULAR_RESULT, attn.as_bytes())
                                .await
                                .is_err()
                            {
                                break;
                            }
                        } else if !resp_buf.is_empty()
                            && (writer.write_all(&resp_buf).await.is_err()
                                || writer.flush().await.is_err())
                        {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        log::debug!("[conn={}] Client disconnected", self.connection_id);
                        break;
                    }
                    Err(e) => {
                        log::error!("[conn={}] Read error: {}", self.connection_id, e);
                        break;
                    }
                }
            }
        }

        if let Some(sid) = self.session_id.take() {
            self.session_pool.checkin(self.db.as_ref(), sid);
        }

        Ok(())
    }

    async fn dispatch_tds_message<W: AsyncWriteExt + Unpin>(
        &mut self,
        header: packet::PacketHeader,
        data: Vec<u8>,
        mut writer: W,
    ) -> Result<(), String> {
        crate::session::log_packet(self.connection_id, "packet", &header, &data);

        if header.status & packet::STATUS_RESET != 0 {
            log::debug!("[conn={}] STATUS_RESET connection", self.connection_id);
            let old_db = self.database.clone();
            self.prepared_stmts.clear();
            self.tx_descriptor = 0;
            self.active_savepoints.clear();
            self.database = self.initial_database.clone();
            if !old_db.eq_ignore_ascii_case(&self.database) {
                self.pending_envchange_db = Some((self.database.clone(), old_db));
            }
            if let Some(sid) = self.session_id {
                let _ = self.db.reset_session(sid);
                let _ = self.db.set_session_database(sid, self.database.clone());
                let _ = self
                    .db
                    .execute_session_batch_sql(sid, "SET LOCK_TIMEOUT -1");
            }
        }

        match header.packet_type {
            SQL_BATCH => match self.handle_sql_batch(&data, &mut writer).await {
                Ok(_) => {}
                Err(e) => {
                    log::error!("[conn={}] SQL batch error: {}", self.connection_id, e);
                    let err_resp = build_error_response(&e);
                    let _ = packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data).await;
                }
            },
            RPC => match parse_rpc(&data) {
                Ok(Some(rpc)) => match rpc {
                    RpcRequest::Sql(sql_req) => {
                        let (preamble, outputs) =
                            build_param_preamble_with_outputs(&sql_req.params);
                        let base_sql = if preamble.is_empty() {
                            sql_req.sql
                        } else {
                            format!("{}{}", preamble, sql_req.sql)
                        };
                        let full_sql = append_output_sentinel(&base_sql, &outputs);
                        match self
                            .execute_sql_with_outputs(full_sql.trim(), &outputs, &mut writer)
                            .await
                        {
                            Ok(_) => {}
                            Err(e) => {
                                log::error!("RPC SQL error: {}", e);
                                let err_resp = build_error_response(&e);
                                let _ = packet::write_packet(
                                    &mut writer,
                                    TABULAR_RESULT,
                                    &err_resp.data,
                                )
                                .await;
                            }
                        }
                    }
                    RpcRequest::StoredProcedure(sp_req) => {
                        let (full_sql, outputs) =
                            build_stored_proc_exec_with_outputs(&sp_req.name, &sp_req.params);
                        log::debug!(
                            "[conn={}] StoredProcedure RPC: {}",
                            self.connection_id,
                            full_sql
                        );
                        match self
                            .execute_sql_with_outputs(full_sql.trim(), &outputs, &mut writer)
                            .await
                        {
                            Ok(_) => {}
                            Err(e) => {
                                log::error!("RPC StoredProcedure error: {}", e);
                                let err_resp = build_error_response(&e);
                                let _ = packet::write_packet(
                                    &mut writer,
                                    TABULAR_RESULT,
                                    &err_resp.data,
                                )
                                .await;
                            }
                        }
                    }
                    RpcRequest::Cursor(cursor_req) => {
                        log::debug!(
                            "[conn={}] Cursor RPC: {:?}",
                            self.connection_id,
                            cursor_req.cursor_op
                        );
                        if let Some(session_id) = self.session_id {
                            match cursor_req.cursor_op {
                                CursorOp::Open => {
                                    let sql = cursor_req.sql.unwrap_or_default();
                                    let scroll_opt = cursor_req.scroll_opt.unwrap_or(0);
                                    match self.db.cursor_rpc_open(session_id, &sql, scroll_opt) {
                                        Ok((handle, _result)) => {
                                            let mut buf = PacketBuilder::new();
                                            tokens::write_output_int(&mut buf, "@cursor", handle);
                                            tokens::write_done(&mut buf, tokens::DONE_FINAL, 0, 0);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                buf.as_bytes(),
                                            )
                                            .await;
                                        }
                                        Err(e) => {
                                            let err_resp = build_error_response(&e);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                &err_resp.data,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                CursorOp::Fetch => {
                                    let handle = cursor_req.cursor_handle.unwrap_or(0);
                                    let fetch_type = cursor_req.fetch_type.unwrap_or(2);
                                    let row_num = cursor_req.row_num.unwrap_or(0);
                                    let n_rows = cursor_req.n_rows.unwrap_or(1);
                                    match self.db.cursor_rpc_fetch(
                                        session_id, handle, fetch_type, row_num, n_rows,
                                    ) {
                                        Ok(fetch_result) => {
                                            if fetch_result.rows.is_empty() {
                                                let mut buf = PacketBuilder::new();
                                                tokens::write_done(
                                                    &mut buf,
                                                    tokens::DONE_FINAL,
                                                    0,
                                                    0,
                                                );
                                                let _ = packet::write_packet(
                                                    &mut writer,
                                                    TABULAR_RESULT,
                                                    buf.as_bytes(),
                                                )
                                                .await;
                                            } else {
                                                let mut buf = PacketBuilder::new();
                                                let col_types: Vec<_> = fetch_result.column_types.iter()
                                                                    .map(crate::tds::type_mapping::runtime_type_to_tds)
                                                                    .collect();
                                                tokens::write_colmetadata(
                                                    &mut buf,
                                                    &fetch_result.columns,
                                                    &col_types,
                                                );
                                                for row in &fetch_result.rows {
                                                    tokens::write_row(&mut buf, row, &col_types, 0);
                                                }
                                                tokens::write_done(
                                                    &mut buf,
                                                    tokens::DONE_FINAL | tokens::DONE_COUNT,
                                                    0,
                                                    fetch_result.rows.len() as u64,
                                                );
                                                let _ = packet::write_packet(
                                                    &mut writer,
                                                    TABULAR_RESULT,
                                                    buf.as_bytes(),
                                                )
                                                .await;
                                            }
                                        }
                                        Err(e) => {
                                            let err_resp = build_error_response(&e);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                &err_resp.data,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                CursorOp::Close => {
                                    let handle = cursor_req.cursor_handle.unwrap_or(0);
                                    match self.db.cursor_rpc_close(session_id, handle) {
                                        Ok(()) => {
                                            let mut buf = PacketBuilder::new();
                                            tokens::write_done(&mut buf, tokens::DONE_FINAL, 0, 0);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                buf.as_bytes(),
                                            )
                                            .await;
                                        }
                                        Err(e) => {
                                            let err_resp = build_error_response(&e);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                &err_resp.data,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                CursorOp::Unprepare => {
                                    let handle = cursor_req.cursor_handle.unwrap_or(0);
                                    match self.db.cursor_rpc_deallocate(session_id, handle) {
                                        Ok(()) => {
                                            let mut buf = PacketBuilder::new();
                                            tokens::write_done(&mut buf, tokens::DONE_FINAL, 0, 0);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                buf.as_bytes(),
                                            )
                                            .await;
                                        }
                                        Err(e) => {
                                            let err_resp = build_error_response(&e);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                &err_resp.data,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                CursorOp::Prepare | CursorOp::PrepExec => {
                                    let sql = match cursor_req.sql {
                                        Some(ref s) if !s.is_empty() => s.clone(),
                                        _ => {
                                            let err = DbError::Execution(
                                                "cursor prepare requires SQL statement".into(),
                                            );
                                            let err_resp = build_error_response(&err);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                &err_resp.data,
                                            )
                                            .await;
                                            return Ok(());
                                        }
                                    };
                                    let scroll_opt = cursor_req.scroll_opt.unwrap_or(0);
                                    match self.db.cursor_rpc_open(session_id, &sql, scroll_opt) {
                                        Ok((handle, _result)) => {
                                            let mut buf = PacketBuilder::new();
                                            tokens::write_output_int(&mut buf, "@cursor", handle);
                                            tokens::write_done(&mut buf, tokens::DONE_FINAL, 0, 0);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                buf.as_bytes(),
                                            )
                                            .await;
                                        }
                                        Err(e) => {
                                            let err_resp = build_error_response(&e);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                &err_resp.data,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                CursorOp::Execute => {
                                    let handle = cursor_req.cursor_handle.unwrap_or(0);
                                    let scroll_opt = cursor_req.scroll_opt.unwrap_or(0);
                                    let n_rows = cursor_req.n_rows.unwrap_or(1);
                                    match self.db.cursor_rpc_fetch(session_id, handle, 2, 0, n_rows)
                                    {
                                        Ok(fetch_result) => {
                                            let _ = scroll_opt;
                                            if fetch_result.rows.is_empty() {
                                                let mut buf = PacketBuilder::new();
                                                tokens::write_output_int(
                                                    &mut buf, "@cursor", handle,
                                                );
                                                tokens::write_done(
                                                    &mut buf,
                                                    tokens::DONE_FINAL,
                                                    0,
                                                    0,
                                                );
                                                let _ = packet::write_packet(
                                                    &mut writer,
                                                    TABULAR_RESULT,
                                                    buf.as_bytes(),
                                                )
                                                .await;
                                            } else {
                                                let mut buf = PacketBuilder::new();
                                                let col_types: Vec<_> = fetch_result.column_types.iter()
                                                                    .map(crate::tds::type_mapping::runtime_type_to_tds)
                                                                    .collect();
                                                tokens::write_output_int(
                                                    &mut buf, "@cursor", handle,
                                                );
                                                tokens::write_colmetadata(
                                                    &mut buf,
                                                    &fetch_result.columns,
                                                    &col_types,
                                                );
                                                for row in &fetch_result.rows {
                                                    tokens::write_row(&mut buf, row, &col_types, 0);
                                                }
                                                tokens::write_done(
                                                    &mut buf,
                                                    tokens::DONE_FINAL | tokens::DONE_COUNT,
                                                    0,
                                                    fetch_result.rows.len() as u64,
                                                );
                                                let _ = packet::write_packet(
                                                    &mut writer,
                                                    TABULAR_RESULT,
                                                    buf.as_bytes(),
                                                )
                                                .await;
                                            }
                                        }
                                        Err(e) => {
                                            let err_resp = build_error_response(&e);
                                            let _ = packet::write_packet(
                                                &mut writer,
                                                TABULAR_RESULT,
                                                &err_resp.data,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                CursorOp::Option => {
                                    let _ = cursor_req;
                                    let mut buf = PacketBuilder::new();
                                    tokens::write_done(&mut buf, tokens::DONE_FINAL, 0, 0);
                                    let _ = packet::write_packet(
                                        &mut writer,
                                        TABULAR_RESULT,
                                        buf.as_bytes(),
                                    )
                                    .await;
                                }
                            }
                        } else {
                            let err = DbError::Execution("no session for cursor operation".into());
                            let err_resp = build_error_response(&err);
                            let _ =
                                packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data)
                                    .await;
                        }
                    }
                    RpcRequest::Prepare(req) => {
                        let handle = self.next_prepared_handle;
                        self.next_prepared_handle =
                            self.next_prepared_handle.wrapping_add(1).max(1);
                        let param_decls = parse_param_decl(&req.param_decl);
                        let stmt = PreparedStatement {
                            sql: req.sql.clone(),
                            param_decls,
                        };
                        self.prepared_stmts.insert(handle, stmt);
                        let mut buf = PacketBuilder::new();
                        let int_ti = crate::tds::type_mapping::runtime_type_to_tds(
                            &tsql_lite_core::types::DataType::Int,
                        );
                        tokens::write_returnstatus(&mut buf, 0);
                        tokens::write_returnvalue(
                            &mut buf,
                            0,
                            "@handle",
                            &tsql_lite_core::types::Value::Int(handle as i32),
                            &int_ti,
                        );
                        tokens::write_doneproc(&mut buf, tokens::DONE_FINAL, 0, 0);
                        let _ =
                            packet::write_packet(&mut writer, TABULAR_RESULT, buf.as_bytes()).await;
                    }
                    RpcRequest::Execute(req) => {
                        let handle = req.stmt_handle as u32;
                        if let Some(stmt) = self.prepared_stmts.get(&handle) {
                            let param_decls = &stmt.param_decls;
                            let preamble =
                                build_param_preamble_with_decls(&req.params, param_decls);
                            let full_sql = if preamble.is_empty() {
                                stmt.sql.clone()
                            } else {
                                format!("{}{}", preamble, stmt.sql)
                            };
                            match self.execute_sql(full_sql.trim(), &mut writer).await {
                                Ok(_) => {}
                                Err(e) => {
                                    log::error!("sp_execute error: {}", e);
                                    let err_resp = build_error_response(&e);
                                    let _ = packet::write_packet(
                                        &mut writer,
                                        TABULAR_RESULT,
                                        &err_resp.data,
                                    )
                                    .await;
                                }
                            }
                        } else {
                            let err = DbError::Execution(format!(
                                "Invalid statement handle: {}",
                                req.stmt_handle
                            ));
                            let err_resp = build_error_response(&err);
                            let _ =
                                packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data)
                                    .await;
                        }
                    }
                    RpcRequest::Unprepare(req) => {
                        let handle = req.stmt_handle as u32;
                        self.prepared_stmts.remove(&handle);
                        let mut buf = PacketBuilder::new();
                        tokens::write_returnstatus(&mut buf, 0);
                        tokens::write_doneproc(&mut buf, tokens::DONE_FINAL, 0, 0);
                        let _ =
                            packet::write_packet(&mut writer, TABULAR_RESULT, buf.as_bytes()).await;
                    }
                    RpcRequest::PrepExec(req) => {
                        let handle = self.next_prepared_handle;
                        self.next_prepared_handle =
                            self.next_prepared_handle.wrapping_add(1).max(1);
                        let param_decls = parse_param_decl(&req.param_decl);
                        let stmt = PreparedStatement {
                            sql: req.sql.clone(),
                            param_decls: param_decls.clone(),
                        };
                        self.prepared_stmts.insert(handle, stmt);
                        let preamble = build_param_preamble_with_decls(&req.params, &param_decls);
                        let base_sql = format!(
                            "DECLARE @__rpc_prep_handle INT = {};\n{}{}",
                            handle, preamble, req.sql
                        );
                        let outputs = vec![crate::tds::rpc::OutputParamBinding {
                            ordinal: 0,
                            param_name: "@handle".to_string(),
                            var_name: "@__rpc_prep_handle".to_string(),
                        }];
                        let full_sql = append_output_sentinel(&base_sql, &outputs);
                        match self
                            .execute_sql_with_outputs(full_sql.trim(), &outputs, &mut writer)
                            .await
                        {
                            Ok(_) => {}
                            Err(e) => {
                                log::error!("sp_prepexec error: {}", e);
                                let err_resp = build_error_response(&e);
                                let _ = packet::write_packet(
                                    &mut writer,
                                    TABULAR_RESULT,
                                    &err_resp.data,
                                )
                                .await;
                            }
                        }
                    }
                    RpcRequest::ResetConnection => {
                        self.prepared_stmts.clear();
                        self.tx_descriptor = 0;
                        self.active_savepoints.clear();
                        self.database = self.initial_database.clone();
                        if let Some(sid) = self.session_id {
                            let _ = self.db.reset_session(sid);
                            let _ = self.db.set_session_database(sid, self.database.clone());
                        }
                        let mut buf = PacketBuilder::new();
                        tokens::write_done(&mut buf, tokens::DONE_FINAL, 0, 0);
                        let _ =
                            packet::write_packet(&mut writer, TABULAR_RESULT, buf.as_bytes()).await;
                    }
                    RpcRequest::Catalog(cat_req) => {
                        let sql = if matches!(cat_req.proc, CatalogProc::Columns) {
                            let parse_int_param = |pos: usize, name: &str| -> Option<i32> {
                                cat_req
                                    .params
                                    .iter()
                                    .find(|p| {
                                        !p.name.is_empty() && p.name.eq_ignore_ascii_case(name)
                                    })
                                    .or_else(|| cat_req.params.get(pos))
                                    .and_then(|p| {
                                        let s = p.value_sql.trim();
                                        if s.is_empty() || s.eq_ignore_ascii_case("NULL") {
                                            None
                                        } else {
                                            s.parse::<i32>().ok()
                                        }
                                    })
                            };
                            let odbc_ver = parse_int_param(4, "@ODBCVer").unwrap_or(3);
                            let raw_sql = build_catalog_sql(CatalogProc::Columns, &cat_req.params);
                            if let Some(session_id) = self.session_id {
                                match self.db.execute_session_batch_sql(session_id, &raw_sql) {
                                    Ok(maybe_qr) => {
                                        let mut raw_rows = Vec::new();
                                        if let Some(qr) = maybe_qr {
                                            let as_str = |row: &[tsql_lite_core::types::Value], idx: usize| {
                                                match row.get(idx) {
                                                    Some(tsql_lite_core::types::Value::VarChar(s))
                                                    | Some(tsql_lite_core::types::Value::NVarChar(s))
                                                    | Some(tsql_lite_core::types::Value::Char(s))
                                                    | Some(tsql_lite_core::types::Value::NChar(s)) => {
                                                        s.clone()
                                                    }
                                                    _ => String::new(),
                                                }
                                            };
                                            let as_i32 = |row: &[tsql_lite_core::types::Value], idx: usize| {
                                                match row.get(idx) {
                                                    Some(tsql_lite_core::types::Value::Int(v)) => *v,
                                                    Some(tsql_lite_core::types::Value::SmallInt(v)) => *v as i32,
                                                    Some(tsql_lite_core::types::Value::TinyInt(v)) => *v as i32,
                                                    Some(tsql_lite_core::types::Value::BigInt(v)) => *v as i32,
                                                    _ => 0,
                                                }
                                            };
                                            let as_bool = |row: &[tsql_lite_core::types::Value], idx: usize| {
                                                match row.get(idx) {
                                                    Some(tsql_lite_core::types::Value::Bit(b)) => *b,
                                                    Some(tsql_lite_core::types::Value::Int(v)) => *v != 0,
                                                    Some(tsql_lite_core::types::Value::TinyInt(v)) => *v != 0,
                                                    _ => false,
                                                }
                                            };
                                            for row in &qr.rows {
                                                raw_rows.push(crate::tds::columns_info::RawColumnMeta {
                                                    table_qualifier: as_str(row, 0),
                                                    table_owner: as_str(row, 1),
                                                    table_name: as_str(row, 2),
                                                    column_name: as_str(row, 3),
                                                    type_name: as_str(row, 4),
                                                    system_type_id: as_i32(row, 5) as u8,
                                                    max_length: as_i32(row, 6) as i16,
                                                    precision: as_i32(row, 7) as u8,
                                                    scale: as_i32(row, 8) as u8,
                                                    is_nullable: as_bool(row, 9),
                                                    column_id: as_i32(row, 10),
                                                    is_sparse: as_bool(row, 11),
                                                    is_column_set: as_bool(row, 12),
                                                    is_computed: as_bool(row, 13),
                                                    is_identity: as_bool(row, 14),
                                                    column_def: None,
                                                });
                                            }
                                        }
                                        let mut buf = PacketBuilder::with_capacity(4096);
                                        crate::tds::columns_info::write_sp_columns_100_response(
                                            &mut buf, &raw_rows, odbc_ver,
                                        );
                                        let _ = packet::write_packet(
                                            &mut writer,
                                            TABULAR_RESULT,
                                            buf.as_bytes(),
                                        )
                                        .await;
                                    }
                                    Err(e) => {
                                        let err_resp = build_error_response(&e);
                                        let _ = packet::write_packet(
                                            &mut writer,
                                            TABULAR_RESULT,
                                            &err_resp.data,
                                        )
                                        .await;
                                    }
                                }
                            } else {
                                let err = DbError::Execution(
                                    "no session for sp_columns_100 operation".into(),
                                );
                                let err_resp = build_error_response(&err);
                                let _ = packet::write_packet(
                                    &mut writer,
                                    TABULAR_RESULT,
                                    &err_resp.data,
                                )
                                .await;
                            }
                            String::new()
                        } else if matches!(cat_req.proc, CatalogProc::DataTypeInfo) {
                            let parse_int_param = |pos: usize, name: &str| -> Option<i32> {
                                cat_req
                                    .params
                                    .iter()
                                    .find(|p| {
                                        !p.name.is_empty() && p.name.eq_ignore_ascii_case(name)
                                    })
                                    .or_else(|| cat_req.params.get(pos))
                                    .and_then(|p| {
                                        let s = p.value_sql.trim();
                                        if s.is_empty() || s.eq_ignore_ascii_case("NULL") {
                                            None
                                        } else {
                                            s.parse::<i32>().ok()
                                        }
                                    })
                            };
                            let data_type = parse_int_param(0, "@data_type").map(|v| v as i16);
                            let odbc_ver = parse_int_param(1, "@ODBCVer").unwrap_or(3);
                            let mut buf = PacketBuilder::with_capacity(4096);
                            crate::tds::datatype_info::write_datatype_info_response(
                                &mut buf, data_type, odbc_ver,
                            );
                            let _ =
                                packet::write_packet(&mut writer, TABULAR_RESULT, buf.as_bytes())
                                    .await;
                            String::new()
                        } else if matches!(cat_req.proc, CatalogProc::DescribeCursor) {
                            let cursor_handle = cat_req
                                .params
                                .get(2)
                                .and_then(|p| p.value_sql.parse::<i32>().ok())
                                .unwrap_or(0);
                            if let Some(session_id) = self.session_id {
                                match self.db.cursor_rpc_fetch(
                                    session_id,
                                    cursor_handle,
                                    2,
                                    0,
                                    1,
                                ) {
                                    Ok(fetch_result) => {
                                        let mut buf = PacketBuilder::new();
                                        let col_names = vec![
                                            "reference_name".to_string(),
                                            "cursor_name".to_string(),
                                            "cursor_scope".to_string(),
                                            "status".to_string(),
                                            "model".to_string(),
                                            "concurrency".to_string(),
                                            "scrollable".to_string(),
                                            "open_status".to_string(),
                                            "cursor_rows".to_string(),
                                            "fetch_status".to_string(),
                                            "column_count".to_string(),
                                            "row_count".to_string(),
                                            "last_operation".to_string(),
                                            "cursor_handle".to_string(),
                                        ];
                                        let col_types: Vec<_> = col_names
                                            .iter()
                                            .map(|_| {
                                                crate::tds::type_mapping::runtime_type_to_tds(
                                                    &tsql_lite_core::types::DataType::Int,
                                                )
                                            })
                                            .collect();
                                        let cursor_name =
                                            format!("#rpc_cursor_{}", cursor_handle);
                                        let row = vec![
                                            tsql_lite_core::types::Value::NVarChar(
                                                cursor_name.clone(),
                                            ),
                                            tsql_lite_core::types::Value::NVarChar(cursor_name),
                                            tsql_lite_core::types::Value::Int(1),
                                            tsql_lite_core::types::Value::Int(0),
                                            tsql_lite_core::types::Value::Int(0),
                                            tsql_lite_core::types::Value::Int(1),
                                            tsql_lite_core::types::Value::Int(1),
                                            tsql_lite_core::types::Value::Int(
                                                if fetch_result.rows.is_empty() {
                                                    0
                                                } else {
                                                    1
                                                },
                                            ),
                                            tsql_lite_core::types::Value::Int(
                                                fetch_result.rows.len() as i32,
                                            ),
                                            tsql_lite_core::types::Value::Int(
                                                fetch_result.fetch_status,
                                            ),
                                            tsql_lite_core::types::Value::Int(
                                                fetch_result.columns.len() as i32,
                                            ),
                                            tsql_lite_core::types::Value::Int(
                                                fetch_result.rows.len() as i32,
                                            ),
                                            tsql_lite_core::types::Value::Int(0),
                                            tsql_lite_core::types::Value::Int(cursor_handle),
                                        ];
                                        tokens::write_colmetadata(
                                            &mut buf, &col_names, &col_types,
                                        );
                                        tokens::write_row(&mut buf, &row, &col_types, 0);
                                        tokens::write_done(
                                            &mut buf,
                                            tokens::DONE_FINAL | tokens::DONE_COUNT,
                                            0,
                                            1,
                                        );
                                        let _ = packet::write_packet(
                                            &mut writer,
                                            TABULAR_RESULT,
                                            buf.as_bytes(),
                                        )
                                        .await;
                                    }
                                    Err(e) => {
                                        let err_resp = build_error_response(&e);
                                        let _ = packet::write_packet(
                                            &mut writer,
                                            TABULAR_RESULT,
                                            &err_resp.data,
                                        )
                                        .await;
                                    }
                                }
                            } else {
                                let err = DbError::Execution(
                                    "no session for cursor operation".into(),
                                );
                                let err_resp = build_error_response(&err);
                                let _ = packet::write_packet(
                                    &mut writer,
                                    TABULAR_RESULT,
                                    &err_resp.data,
                                )
                                .await;
                            }
                            String::new()
                        } else {
                            build_catalog_sql(cat_req.proc, &cat_req.params)
                        };
                        if !sql.is_empty() {
                            match self.execute_sql(&sql, &mut writer).await {
                                Ok(_) => {}
                                Err(e) => {
                                    log::error!("Catalog RPC error: {}", e);
                                    let err_resp = build_error_response(&e);
                                    let _ = packet::write_packet(
                                        &mut writer,
                                        TABULAR_RESULT,
                                        &err_resp.data,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                },
                Ok(None) => {
                    let preview_len = data.len().min(96);
                    log::warn!(
                        "[conn={}] Unsupported RPC request ({} bytes), first {} bytes: {:02X?}",
                        self.connection_id,
                        data.len(),
                        preview_len,
                        &data[..preview_len]
                    );
                    let err = DbError::Parse("unsupported RPC request".into());
                    let err_resp = build_error_response(&err);
                    let _ = packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data).await;
                }
                Err(e) => {
                    let err = tsql_lite_core::error::DbError::Parse(e.to_string());
                    let err_resp = build_error_response(&err);
                    let _ = packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data).await;
                }
            },
            BULK_LOAD => {
                log::info!("[conn={}] BULK_LOAD received", self.connection_id);
                if let Some(session_id) = self.session_id {
                    let (active, target, columns, received_metadata) = self
                        .db
                        .session_options(session_id)
                        .map(|_opts| self.db.get_bulk_load_state(session_id))
                        .unwrap_or((false, None, None, false));

                    if let (true, Some(target), Some(columns)) = (active, target, columns) {
                        let mut reader = packet::PacketReader::new(&data);
                        let mut column_types = Vec::new();

                        if !received_metadata {
                            let token = reader.read_u8().map_err(|e| e.to_string())?;
                            if token != tokens::COLMETADATA_TOKEN {
                                return Err(format!(
                                    "Expected COLMETADATA (0x81), got 0x{:02X}",
                                    token
                                ));
                            }
                            let count = reader.read_u16_le().map_err(|e| e.to_string())? as usize;
                            for _ in 0..count {
                                reader.skip(4).map_err(|e| e.to_string())?;
                                let _flags = reader.read_u16_le().map_err(|e| e.to_string())?;
                                let ti = crate::tds::type_mapping::read_type_info(&mut reader)
                                    .map_err(|e| e.to_string())?;
                                column_types.push(ti);
                                let name_len =
                                    reader.read_u8().map_err(|e| e.to_string())? as usize;
                                let _name =
                                    reader.read_utf16le(name_len).map_err(|e| e.to_string())?;
                            }
                            self.db
                                .set_bulk_load_active(
                                    session_id,
                                    true,
                                    target.clone(),
                                    columns.clone(),
                                    true,
                                )
                                .map_err(|e| e.to_string())?;
                        }

                        match parse_bulk_load_data(&data, &columns) {
                            Ok(bulk_data) => {
                                log::info!(
                                    "[conn={}] Parsed {} bulk rows for table {}",
                                    self.connection_id,
                                    bulk_data.rows.len(),
                                    target.name
                                );

                                let mut sql = String::new();
                                let col_names: Vec<String> =
                                    columns.iter().map(|c| c.name.clone()).collect();
                                let col_list = col_names.join(", ");

                                for row in bulk_data.rows {
                                    let vals: Vec<String> =
                                        row.iter().map(|v| v.to_sql_literal()).collect();
                                    sql.push_str(&format!(
                                        "INSERT INTO {}.{} ({}) VALUES ({});\n",
                                        target.schema_or_dbo(),
                                        target.name,
                                        col_list,
                                        vals.join(", ")
                                    ));
                                }

                                self.db
                                    .set_bulk_load_active(
                                        session_id,
                                        false,
                                        target.clone(),
                                        columns.clone(),
                                        false,
                                    )
                                    .map_err(|e| e.to_string())?;

                                match self.execute_sql(&sql, &mut writer).await {
                                    Ok(_) => {}
                                    Err(e) => {
                                        log::error!("Bulk insert execution error: {}", e);
                                        let err_resp = build_error_response(&e);
                                        let _ = packet::write_packet(
                                            &mut writer,
                                            TABULAR_RESULT,
                                            &err_resp.data,
                                        )
                                        .await;
                                    }
                                }
                            }
                            Err(e) => {
                                log::error!("Bulk data parse error: {}", e);
                                let err = DbError::Parse(e.to_string());
                                let err_resp = build_error_response(&err);
                                let _ = packet::write_packet(
                                    &mut writer,
                                    TABULAR_RESULT,
                                    &err_resp.data,
                                )
                                .await;
                            }
                        }
                    } else {
                        log::warn!(
                            "[conn={}] Received BULK_LOAD but bulk load was not expected",
                            self.connection_id
                        );
                    }
                }
            }
            TRANSACTION_MANAGER => {
                if let Err(e) =
                    super::tx_handler::handle_transaction_manager(self, &data, &mut writer).await
                {
                    log::error!(
                        "[conn={}] Transaction manager error: {}",
                        self.connection_id,
                        e
                    );
                    let err_resp = build_error_response(&e);
                    let _ = packet::write_packet(&mut writer, TABULAR_RESULT, &err_resp.data).await;
                }
            }
            ATTENTION => {
                log::debug!("[conn={}] ATTENTION received", self.connection_id);
                self.cancel_flag.store(false, Ordering::SeqCst);
                let mut attn = PacketBuilder::new();
                tokens::write_done(&mut attn, tokens::DONE_ATTN, 0, 0);
                let _ = packet::write_packet(&mut writer, TABULAR_RESULT, attn.as_bytes()).await;
            }
            _ => {
                log::warn!(
                    "[conn={}] Unsupported packet type 0x{:02X}",
                    self.connection_id,
                    header.packet_type
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_bytes_matches_equality() {
        assert!(ct_eq_bytes(b"", b""));
        assert!(ct_eq_bytes(b"secret", b"secret"));
        assert!(!ct_eq_bytes(b"secret", b"secrex"));
        assert!(!ct_eq_bytes(b"secret", b"secret1"));
        assert!(!ct_eq_bytes(b"a", b""));
    }

    #[test]
    fn prelogin_encryption_negotiation_matrix() {
        // Server without TLS must always reply ENCRYPT_NOT_SUP (0x02) and stay plaintext.
        assert_eq!(
            negotiate_prelogin_encryption(false, ENCRYPT_OFF),
            (ENCRYPT_NOT_SUP, false)
        );
        assert_eq!(
            negotiate_prelogin_encryption(false, ENCRYPT_ON),
            (ENCRYPT_NOT_SUP, false)
        );
        assert_eq!(
            negotiate_prelogin_encryption(false, ENCRYPT_NOT_SUP),
            (ENCRYPT_NOT_SUP, false)
        );
        assert_eq!(
            negotiate_prelogin_encryption(false, ENCRYPT_REQUIRED),
            (ENCRYPT_NOT_SUP, false)
        );

        // Server with TLS upgrades OFF/ON/REQUIRED to full-session TLS (ENCRYPT_ON)
        // and honors ENCRYPT_NOT_SUP as plaintext.
        assert_eq!(
            negotiate_prelogin_encryption(true, ENCRYPT_OFF),
            (ENCRYPT_ON, true)
        );
        assert_eq!(
            negotiate_prelogin_encryption(true, ENCRYPT_ON),
            (ENCRYPT_ON, true)
        );
        assert_eq!(
            negotiate_prelogin_encryption(true, ENCRYPT_REQUIRED),
            (ENCRYPT_ON, true)
        );
        assert_eq!(
            negotiate_prelogin_encryption(true, ENCRYPT_NOT_SUP),
            (ENCRYPT_NOT_SUP, false)
        );
    }

    #[test]
    fn loginack_tds_version_negotiation_matrix() {
        assert_eq!(negotiate_loginack_tds_version(0x7400_0004), 0x7400_0004);
        assert_eq!(negotiate_loginack_tds_version(0x730B_0003), 0x730B_0003);
        assert_eq!(negotiate_loginack_tds_version(0x7209_0002), 0x7209_0002);
        assert_eq!(negotiate_loginack_tds_version(0x7100_0001), 0x7100_0001);
        assert_eq!(negotiate_loginack_tds_version(0x7000_0000), 0x7000_0000);
        // Unknown/future versions cap at TDS 7.4.
        assert_eq!(negotiate_loginack_tds_version(0x7500_0000), 0x7400_0004);
        assert_eq!(negotiate_loginack_tds_version(0), 0x7400_0004);
    }

    #[test]
    fn catalog_sql_handles_null_nvarchar_escaping_and_schema_id() {
        use crate::tds::rpc::RpcParam;
        let p = |name: &str, value_sql: &str| RpcParam {
            name: name.to_string(),
            type_name: "NVARCHAR(128)".to_string(),
            value_sql: value_sql.to_string(),
            tvp_rows: None,
            is_output: false,
        };

        let tables_sql = build_catalog_sql(
            CatalogProc::Tables,
            &[p("", "NULL"), p("", "N'%'")],
        );
        assert!(tables_sql.contains("s.schema_id"));
        assert!(!tables_sql.contains("s.id"));
        assert!(tables_sql.contains("t.name LIKE N'%'"));
        assert!(tables_sql.contains("s.name LIKE N'%'"));
        assert!(!tables_sql.contains("'NULL'"));
        assert!(!tables_sql.contains("'N'%'"));

        // Named parameters out of positional order + embedded quote escaping.
        let named_sql = build_catalog_sql(
            CatalogProc::Tables,
            &[
                p("@table_owner", "N'dbo'"),
                p("@table_name", "N'O''Brien'"),
            ],
        );
        assert!(named_sql.contains("t.name LIKE N'O''Brien'"));
        assert!(named_sql.contains("s.name LIKE N'dbo'"));

        let cols_sql = build_catalog_sql(
            CatalogProc::Columns,
            &[p("", "NULL"), p("", "N'dbo'"), p("", "NULL"), p("", "'Id'")],
        );
        assert!(cols_sql.contains("JOIN sys.schemas s ON o.schema_id = s.schema_id"));
        assert!(cols_sql.contains("o.type IN ('U', 'V')"));
        assert!(cols_sql.contains("o.name LIKE N'%'"));
        assert!(cols_sql.contains("s.name LIKE N'dbo'"));
        assert!(cols_sql.contains("c.name LIKE N'Id'"));

        let procs_sql = build_catalog_sql(
            CatalogProc::StoredProcedures,
            &[p("", "NULL"), p("", "N'%'")],
        );
        assert!(procs_sql.contains("FROM sys.procedures p JOIN sys.schemas s ON p.schema_id = s.schema_id"));
        assert!(procs_sql.contains("p.name LIKE N'%'"));
        assert!(procs_sql.contains("s.name LIKE N'%'"));

        // sp_tables includes both tables and views by default, and filters by @table_type.
        assert!(tables_sql.contains("FROM sys.tables"));
        assert!(tables_sql.contains("UNION ALL"));
        assert!(tables_sql.contains("FROM sys.views"));

        let views_only_sql = build_catalog_sql(
            CatalogProc::Tables,
            &[p("", "NULL"), p("", "N'%'"), p("", "NULL"), p("", "N'VIEW'")],
        );
        assert!(!views_only_sql.contains("FROM sys.tables"));
        assert!(views_only_sql.contains("FROM sys.views"));

        let tables_only_sql = build_catalog_sql(
            CatalogProc::Tables,
            &[p("", "NULL"), p("", "N'%'"), p("", "NULL"), p("", "N'TABLE'")],
        );
        assert!(tables_only_sql.contains("FROM sys.tables"));
        assert!(!tables_only_sql.contains("FROM sys.views"));

        let types_sql = build_catalog_sql(CatalogProc::DataTypeInfo, &[]);
        assert!(types_sql.is_empty());
    }
}
