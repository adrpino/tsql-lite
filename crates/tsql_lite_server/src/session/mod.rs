use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tsql_lite_core::SessionId;

use super::pool::SessionPool;
use super::ServerConfig;
use crate::ServerDatabase;

pub mod compat;
pub mod execution;
pub mod handshake;
pub mod response;
mod sql_pipeline;
mod tx_handler;

use crate::tds::packet;

pub(crate) trait AsyncReadWrite:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin
{
}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> AsyncReadWrite for T {}

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

pub struct TdsSession {
    connection_id: u64,
    db: Arc<dyn ServerDatabase>,
    config: Arc<ServerConfig>,
    session_pool: Arc<SessionPool>,
    session_id: Option<SessionId>,
    packet_size: u16,
    database: String,
    initial_database: String,
    pub(crate) pending_envchange_db: Option<(String, String)>,
    prepared_stmts: HashMap<u32, PreparedStatement>,
    pub(crate) next_prepared_handle: u32,
    pub(crate) tx_descriptor: u64,
    pub(crate) next_tx_descriptor: u64,
    pub(crate) active_savepoints: Vec<String>,
    pub(crate) cancel_flag: Arc<AtomicBool>,
    pub(crate) mars_enabled: bool,
    pub(crate) tls_acceptor: Option<Arc<tokio_rustls::TlsAcceptor>>,
}

#[derive(Debug, Clone)]
pub struct PreparedStatement {
    pub sql: String,
    pub param_decls: Vec<(String, String)>,
}

impl TdsSession {
    pub fn new(
        db: Arc<dyn ServerDatabase>,
        config: Arc<ServerConfig>,
        session_pool: Arc<SessionPool>,
    ) -> Self {
        Self::new_with_tls(db, config, session_pool, None)
    }

    pub fn new_with_tls(
        db: Arc<dyn ServerDatabase>,
        config: Arc<ServerConfig>,
        session_pool: Arc<SessionPool>,
        tls_acceptor: Option<Arc<tokio_rustls::TlsAcceptor>>,
    ) -> Self {
        let database = config.database.clone();
        Self {
            connection_id: NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed),
            db,
            config,
            session_pool,
            session_id: None,
            packet_size: 4096,
            initial_database: database.clone(),
            database,
            pending_envchange_db: None,
            prepared_stmts: HashMap::new(),
            next_prepared_handle: 1,
            tx_descriptor: 0,
            next_tx_descriptor: 0,
            active_savepoints: Vec::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            mars_enabled: false,
            tls_acceptor,
        }
    }
}

const SQL_HIGHLIGHT_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "ON",
    "AS",
    "CAST",
    "CONVERT",
    "DECLARE",
    "SET",
    "IF",
    "BEGIN",
    "END",
    "ELSE",
    "EXEC",
    "EXECUTE",
    "INSERT",
    "INTO",
    "UPDATE",
    "DELETE",
    "CREATE",
    "TABLE",
    "VIEW",
    "VALUES",
    "TOP",
    "DISTINCT",
    "ISNULL",
    "SERVERPROPERTY",
    "OBJECT_ID",
    "CROSS APPLY",
];

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub(crate) fn highlight_sql_keywords(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut idx = 0usize;
    let mut prev_word = false;

    while idx < text.len() {
        let rest = &text[idx..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        let ch_len = ch.len_utf8();

        if !prev_word && is_word_char(ch) {
            let mut matched_len: Option<usize> = None;
            for &kw in SQL_HIGHLIGHT_KEYWORDS {
                if rest.len() >= kw.len()
                    && rest.is_char_boundary(kw.len())
                    && rest[..kw.len()].eq_ignore_ascii_case(kw)
                {
                    let next_is_word = rest[kw.len()..].chars().next().is_some_and(is_word_char);
                    if !next_is_word {
                        matched_len = Some(kw.len());
                        break;
                    }
                }
            }
            if let Some(len) = matched_len {
                out.push_str("\x1b[1;36m");
                out.push_str(&rest[..len]);
                out.push_str("\x1b[0m");
                idx += len;
                prev_word = true;
                continue;
            }
        }

        out.push(ch);
        prev_word = is_word_char(ch);
        idx += ch_len;
    }

    out
}

pub(crate) fn format_sql_for_log(sql: &str) -> String {
    let text = if std::env::var("TSQL_LITE_LOG_FULL_SQL")
        .or_else(|_| std::env::var("TSQL_LOG_FULL_SQL"))
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        sql.to_string()
    } else {
        truncate_for_log(sql, 4000)
    };

    if std::env::var("TSQL_LITE_LOG_SQL_HIGHLIGHT")
        .or_else(|_| std::env::var("TSQL_LOG_SQL_HIGHLIGHT"))
        .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
    {
        return text;
    }

    highlight_sql_keywords(&text)
}

pub(crate) fn log_sql_execution(connection_id: u64, sql: &str) {
    if false {
        return;
    }

    log::info!(
        "[conn={}] Executing SQL:\n{}",
        connection_id,
        format_sql_for_log(sql)
    );
}

pub(crate) fn truncate_for_log(text: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }

    let cut_at = text
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let mut preview = text[..cut_at].to_string();
    preview.push_str("... [truncated]");
    preview
}

pub(crate) fn log_packet(
    connection_id: u64,
    stage: &str,
    header: &packet::PacketHeader,
    data: &[u8],
) {
    let preview_len = data.len().min(96);
    log::debug!(
        "[conn={}] {} packet type=0x{:02X} len={} preview={:02X?}",
        connection_id,
        stage,
        header.packet_type,
        data.len(),
        &data[..preview_len]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const HI: &str = "\x1b[1;36m";
    const RST: &str = "\x1b[0m";

    #[test]
    fn highlight_sql_keywords_preserves_case_and_matches_multi_word_phrases() {
        let got = highlight_sql_keywords(
            "select TOP 5 Id from dbo.Orders cross apply fn(Id) group by Id order by Id",
        );
        let expected = format!(
            "{HI}select{RST} {HI}TOP{RST} 5 Id {HI}from{RST} dbo.Orders {HI}cross apply{RST} fn(Id) {HI}group by{RST} Id {HI}order by{RST} Id"
        );
        assert_eq!(got, expected);
    }

    #[test]
    fn highlight_sql_keywords_respects_word_boundaries_and_exec_vs_execute() {
        // Substrings inside larger identifiers must NOT be highlighted
        let untouched = "SELECTIVE FROM_DATE ORDER_BY MY_SET OBJECT_ID_2 ISNULLABLE café_select";
        assert_eq!(highlight_sql_keywords(untouched), untouched);

        // EXEC vs EXECUTE both match cleanly
        let got = highlight_sql_keywords("EXEC p1; EXECUTE p2;");
        assert_eq!(got, format!("{HI}EXEC{RST} p1; {HI}EXECUTE{RST} p2;"));
    }

    #[test]
    fn highlight_sql_keywords_handles_unicode_and_punctuation_boundaries() {
        let got = highlight_sql_keywords("SELECT N'café 🚀' AS Label WHERE OBJECT_ID('dbo.T') IS NOT NULL");
        assert_eq!(
            got,
            format!(
                "{HI}SELECT{RST} N'café 🚀' {HI}AS{RST} Label {HI}WHERE{RST} {HI}OBJECT_ID{RST}('dbo.T') IS NOT NULL"
            )
        );
    }
}
