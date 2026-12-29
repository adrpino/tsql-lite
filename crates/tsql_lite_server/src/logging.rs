//! Lightweight, zero-dependency `log::Log` implementation replacing `env_logger`.
//!
//! Supports standard `RUST_LOG` syntax (`info,tsql_lite_server=debug,tiberius=error`),
//! longest-prefix `::`-boundary module matching, RFC 3339 millisecond UTC timestamps
//! without external date/time crates, non-blocking async stderr delivery for the server
//! binary, and `cargo test`-capturable stderr logging for tests.

use std::fmt;
use std::io::Write;
use std::sync::mpsc::{self, Sender};
use std::sync::Once;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// Parsed `RUST_LOG` directive filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFilter {
    default_level: LevelFilter,
    /// Sorted by descending module prefix length so the first prefix match is the most specific.
    directives: Vec<(String, LevelFilter)>,
}

impl LogFilter {
    /// Parse a `RUST_LOG`-style specification (e.g. `"warn,tsql_lite_server=debug,tiberius=error"`).
    pub fn parse(spec: Option<&str>, default_level: LevelFilter) -> Self {
        let mut global = default_level;
        let mut by_target: Vec<(String, LevelFilter)> = Vec::new();

        if let Some(raw) = spec {
            for part in raw.split(',') {
                let token = part.trim();
                if token.is_empty() {
                    continue;
                }
                if let Some((target, lvl_str)) = token.split_once('=') {
                    let target = target.trim();
                    let lvl_str = lvl_str.trim();
                    if let Some(lvl) = parse_level_filter(lvl_str) {
                        if target.is_empty() {
                            global = lvl;
                        } else {
                            upsert_directive(&mut by_target, target, lvl);
                        }
                    }
                } else if let Some(lvl) = parse_level_filter(token) {
                    global = lvl;
                } else {
                    // Bare module name enables TRACE for that module (matches env_logger).
                    upsert_directive(&mut by_target, token, LevelFilter::Trace);
                }
            }
        }

        // Longest prefix first so the first matching directive wins.
        by_target.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));

        Self {
            default_level: global,
            directives: by_target,
        }
    }

    /// Add or override a module filter directive.
    pub fn set_module_level(&mut self, module: &str, level: LevelFilter) {
        let trimmed = module.trim();
        if trimmed.is_empty() {
            self.default_level = level;
            return;
        }
        upsert_directive(&mut self.directives, trimmed, level);
        self.directives
            .sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    }

    /// Highest `LevelFilter` active across global default and all module directives.
    pub fn max_level(&self) -> LevelFilter {
        self.directives
            .iter()
            .map(|(_, lvl)| *lvl)
            .fold(self.default_level, std::cmp::max)
    }

    /// Effective `LevelFilter` for a given log target.
    pub fn level_for(&self, target: &str) -> LevelFilter {
        for (prefix, lvl) in &self.directives {
            if target_matches_prefix(target, prefix) {
                return *lvl;
            }
        }
        self.default_level
    }

    /// Returns `true` if a record with `(target, level)` should be emitted.
    pub fn matches(&self, target: &str, level: Level) -> bool {
        level <= self.level_for(target)
    }
}

fn upsert_directive(list: &mut Vec<(String, LevelFilter)>, target: &str, level: LevelFilter) {
    if let Some(existing) = list.iter_mut().find(|(t, _)| t == target) {
        existing.1 = level;
    } else {
        list.push((target.to_string(), level));
    }
}

fn parse_level_filter(s: &str) -> Option<LevelFilter> {
    if s.eq_ignore_ascii_case("off") {
        Some(LevelFilter::Off)
    } else if s.eq_ignore_ascii_case("error") {
        Some(LevelFilter::Error)
    } else if s.eq_ignore_ascii_case("warn") {
        Some(LevelFilter::Warn)
    } else if s.eq_ignore_ascii_case("info") {
        Some(LevelFilter::Info)
    } else if s.eq_ignore_ascii_case("debug") {
        Some(LevelFilter::Debug)
    } else if s.eq_ignore_ascii_case("trace") {
        Some(LevelFilter::Trace)
    } else {
        None
    }
}

/// Match `target` against module `prefix` respecting Rust `::` module boundaries
/// (`"foo"` matches `"foo"` and `"foo::bar"`, but NOT `"foobar"`).
fn target_matches_prefix(target: &str, prefix: &str) -> bool {
    if target == prefix {
        return true;
    }
    target
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with("::"))
}

/// Pure RFC 3339 millisecond UTC timestamp formatter (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
/// Uses Howard Hinnant's civil-from-days algorithm with zero external dependencies.
pub fn format_utc_timestamp_millis(unix_secs: u64, millis: u32) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sec_of_day = unix_secs % 86_400;
    let hour = sec_of_day / 3_600;
    let minute = (sec_of_day % 3_600) / 60;
    let second = sec_of_day % 60;

    // Civil date from days since 1970-01-01 (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:03}Z",
        millis % 1_000
    )
}

fn current_utc_timestamp_millis() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => format_utc_timestamp_millis(d.as_secs(), d.subsec_millis()),
        Err(_) => format_utc_timestamp_millis(0, 0),
    }
}

/// Pure log record formatter producing `[<ts> <LEVEL> <target>] <message>\n\n`.
pub fn format_log_entry(
    timestamp: &str,
    level: Level,
    target: &str,
    args: fmt::Arguments<'_>,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128);
    let _ = writeln!(buf, "[{timestamp} {level:<5} {target}] {args}");
    let _ = writeln!(buf);
    buf
}

enum LogMsg {
    Line(Vec<u8>),
    Flush(Sender<()>),
}

struct AsyncChannelLogger {
    filter: LogFilter,
    sender: Sender<LogMsg>,
}

impl Log for AsyncChannelLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.matches(metadata.target(), metadata.level())
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let ts = current_utc_timestamp_millis();
        let bytes = format_log_entry(&ts, record.level(), record.target(), *record.args());
        let _ = self.sender.send(LogMsg::Line(bytes));
    }

    fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.sender.send(LogMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

struct TestStderrLogger {
    filter: LogFilter,
}

impl Log for TestStderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.matches(metadata.target(), metadata.level())
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let ts = current_utc_timestamp_millis();
        // `eprintln!` goes through Rust's test output capturer (equivalent to `is_test(true)`).
        eprintln!(
            "[{ts} {:<5} {}] {}",
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

static LOGGER_INIT: Once = Once::new();

/// Initialize the non-blocking background-thread stderr logger for `tsql-lite-server`.
/// Reads `RUST_LOG` if set, falling back to `default_level`.
pub fn init_async_stderr_logger(default_level: LevelFilter) {
    LOGGER_INIT.call_once(|| {
        let env_spec = std::env::var("RUST_LOG").ok();
        let filter = LogFilter::parse(env_spec.as_deref(), default_level);
        let max_level = filter.max_level();

        let (tx, rx) = mpsc::channel::<LogMsg>();
        thread::spawn(move || {
            let stderr = std::io::stderr();
            while let Ok(msg) = rx.recv() {
                // Acquire stderr only for each write/flush so `eprintln!` on other threads
                // (e.g. CLI flag validation errors) can never deadlock against `rx.recv()`.
                let mut handle = stderr.lock();
                match msg {
                    LogMsg::Line(buf) => {
                        if handle.write_all(&buf).is_err() || handle.flush().is_err() {
                            break;
                        }
                    }
                    LogMsg::Flush(ack) => {
                        let _ = handle.flush();
                        let _ = ack.send(());
                    }
                }
            }
        });

        let logger: &'static AsyncChannelLogger =
            Box::leak(Box::new(AsyncChannelLogger { filter, sender: tx }));
        if log::set_logger(logger).is_ok() {
            log::set_max_level(max_level);
        }
    });
}

/// Initialize a `cargo test`-capturable stderr logger (idempotent; safe to call per test).
/// Reads `RUST_LOG` (defaulting to `LevelFilter::Error`) and applies explicit `module_filters`.
pub fn init_test_logger(module_filters: &[(&str, LevelFilter)]) {
    LOGGER_INIT.call_once(|| {
        let env_spec = std::env::var("RUST_LOG").ok();
        let mut filter = LogFilter::parse(env_spec.as_deref(), LevelFilter::Error);
        for &(module, level) in module_filters {
            filter.set_module_level(module, level);
        }
        let max_level = filter.max_level();
        let logger: &'static TestStderrLogger = Box::leak(Box::new(TestStderrLogger { filter }));
        if log::set_logger(logger).is_ok() {
            log::set_max_level(max_level);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_default_and_global_levels() {
        let f = LogFilter::parse(None, LevelFilter::Debug);
        assert_eq!(f.max_level(), LevelFilter::Debug);
        assert!(f.matches("any::mod", Level::Debug));
        assert!(!f.matches("any::mod", Level::Trace));

        let f2 = LogFilter::parse(Some("WARN"), LevelFilter::Debug);
        assert_eq!(f2.max_level(), LevelFilter::Warn);
        assert!(f2.matches("any::mod", Level::Error));
        assert!(f2.matches("any::mod", Level::Warn));
        assert!(!f2.matches("any::mod", Level::Info));

        let f_off = LogFilter::parse(Some("off"), LevelFilter::Debug);
        assert_eq!(f_off.max_level(), LevelFilter::Off);
        assert!(!f_off.matches("any", Level::Error));
    }

    #[test]
    fn module_prefix_boundaries_and_longest_prefix_precedence() {
        let f = LogFilter::parse(
            Some("warn,tsql_lite_server=info,tsql_lite_server::session=debug,tiberius=error"),
            LevelFilter::Error,
        );
        assert_eq!(f.max_level(), LevelFilter::Debug);

        // Unrelated module uses global "warn"
        assert!(f.matches("other::mod", Level::Warn));
        assert!(!f.matches("other::mod", Level::Info));

        // Exact & child module match
        assert!(f.matches("tsql_lite_server", Level::Info));
        assert!(f.matches("tsql_lite_server::pool", Level::Info));
        assert!(!f.matches("tsql_lite_server::pool", Level::Debug));

        // Longest prefix wins for nested child
        assert!(f.matches("tsql_lite_server::session", Level::Debug));
        assert!(f.matches("tsql_lite_server::session::handshake", Level::Debug));
        assert!(!f.matches("tsql_lite_server::session::handshake", Level::Trace));

        // Prefix boundary: `tsql_lite_server_extra` must NOT match `tsql_lite_server`
        assert_eq!(f.level_for("tsql_lite_server_extra"), LevelFilter::Warn);
        assert!(!f.matches("tsql_lite_server_extra", Level::Info));

        // Restricted module
        assert!(f.matches("tiberius::client", Level::Error));
        assert!(!f.matches("tiberius::client", Level::Warn));
    }

    #[test]
    fn bare_module_enables_trace_and_last_duplicate_directive_wins() {
        let f = LogFilter::parse(
            Some("error,my_app,my_app::sub=warn,my_app::sub=info,  ,bad=notalevel,=debug"),
            LevelFilter::Off,
        );
        assert_eq!(f.level_for("unrelated"), LevelFilter::Debug);
        assert_eq!(f.level_for("my_app"), LevelFilter::Trace);
        assert_eq!(f.level_for("my_app::child"), LevelFilter::Trace);
        assert_eq!(f.level_for("my_app::sub"), LevelFilter::Info);
        assert_eq!(f.max_level(), LevelFilter::Trace);
    }

    #[test]
    fn set_module_level_overrides_existing_directive() {
        let mut f = LogFilter::parse(Some("debug,tiberius=debug"), LevelFilter::Info);
        f.set_module_level("tiberius", LevelFilter::Error);
        assert_eq!(f.level_for("tiberius"), LevelFilter::Error);
        assert_eq!(f.level_for("tiberius::tds"), LevelFilter::Error);
        assert_eq!(f.level_for("tsql_lite_server"), LevelFilter::Debug);
    }

    #[test]
    fn format_utc_timestamp_millis_matches_known_dates_and_leap_years() {
        // Unix epoch
        assert_eq!(format_utc_timestamp_millis(0, 0), "1970-01-01T00:00:00.000Z");
        // Leap day 2000-02-29 23:59:59.999Z (divisible by 400 -> leap year)
        assert_eq!(
            format_utc_timestamp_millis(951_868_799, 999),
            "2000-02-29T23:59:59.999Z"
        );
        // Next second rolls to 2000-03-01
        assert_eq!(
            format_utc_timestamp_millis(951_868_800, 7),
            "2000-03-01T00:00:00.007Z"
        );
        // 2024-02-29 (regular leap year)
        assert_eq!(
            format_utc_timestamp_millis(1_709_164_800, 42),
            "2024-02-29T00:00:00.042Z"
        );
        // 2100-02-28 + 1 day -> 2100-03-01 (divisible by 100, NOT 400 -> non-leap)
        assert_eq!(
            format_utc_timestamp_millis(4_107_456_000, 0),
            "2100-02-28T00:00:00.000Z"
        );
        assert_eq!(
            format_utc_timestamp_millis(4_107_542_400, 0),
            "2100-03-01T00:00:00.000Z"
        );
        // Year-end rollover: 2026-12-31T23:59:59.500Z -> 2027-01-01T00:00:00.000Z
        assert_eq!(
            format_utc_timestamp_millis(1_798_761_599, 500),
            "2026-12-31T23:59:59.500Z"
        );
        assert_eq!(
            format_utc_timestamp_millis(1_798_761_600, 0),
            "2027-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn format_log_entry_matches_expected_server_wire_format() {
        let bytes = format_log_entry(
            "2026-12-17T08:15:23.042Z",
            Level::Info,
            "tsql_lite_server::server",
            format_args!("Listening on {}", "127.0.0.1:1433"),
        );
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "[2026-12-17T08:15:23.042Z INFO  tsql_lite_server::server] Listening on 127.0.0.1:1433\n\n"
        );
    }

    #[test]
    fn async_channel_logger_filters_formats_delivers_and_flushes() {
        let (tx, rx) = mpsc::channel::<LogMsg>();
        let logger = AsyncChannelLogger {
            filter: LogFilter::parse(Some("warn,tsql_lite_server=debug"), LevelFilter::Error),
            sender: tx,
        };

        // Allowed debug record on tsql_lite_server
        let ok_args = format_args!("conn {} ready", 7);
        let rec_ok = Record::builder()
            .args(ok_args)
            .level(Level::Debug)
            .target("tsql_lite_server::session")
            .build();
        assert!(logger.enabled(rec_ok.metadata()));
        logger.log(&rec_ok);

        // Filtered-out info record on unrelated target
        let skip_args = format_args!("should be filtered");
        let rec_skip = Record::builder()
            .args(skip_args)
            .level(Level::Info)
            .target("noisy_dep::wire")
            .build();
        assert!(!logger.enabled(rec_skip.metadata()));
        logger.log(&rec_skip);

        // Verify only the allowed record arrived with valid RFC 3339 timestamp & trailing blank line
        match rx.try_recv().expect("expected formatted log line") {
            LogMsg::Line(buf) => {
                let s = String::from_utf8(buf).unwrap();
                assert!(s.starts_with('['));
                assert!(
                    s.contains("Z DEBUG tsql_lite_server::session] conn 7 ready\n\n"),
                    "got: {s}"
                );
            }
            LogMsg::Flush(_) => panic!("unexpected flush before line"),
        }
        assert!(rx.try_recv().is_err(), "filtered record must not be sent");
    }

    #[test]
    fn async_channel_logger_flush_waits_for_worker_drain() {
        use std::sync::{Arc, Mutex};

        let (tx, rx) = mpsc::channel::<LogMsg>();
        let collected = Arc::new(Mutex::new(Vec::<String>::new()));
        let worker_buf = Arc::clone(&collected);
        let handle = thread::spawn(move || {
            while let Ok(msg) = rx.recv() {
                match msg {
                    LogMsg::Line(buf) => {
                        worker_buf
                            .lock()
                            .unwrap()
                            .push(String::from_utf8(buf).unwrap());
                    }
                    LogMsg::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });

        let logger = AsyncChannelLogger {
            filter: LogFilter::parse(Some("info"), LevelFilter::Error),
            sender: tx,
        };
        for i in 0..5 {
            let args = format_args!("msg #{i}");
            let rec = Record::builder()
                .args(args)
                .level(Level::Info)
                .target("tsql_lite_server::server")
                .build();
            logger.log(&rec);
        }
        logger.flush();
        assert_eq!(collected.lock().unwrap().len(), 5);
        drop(logger);
        handle.join().expect("worker exits cleanly on drop");
    }
}
