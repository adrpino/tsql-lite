/// Parse a leading `USE <ident>` or `USE [<ident>]` prefix and return `(db_name, remaining_sql)`.
fn parse_use_prefix(sql: &str) -> Option<(String, &str)> {
    let trimmed = sql.trim();
    if trimmed.len() < 4 || !trimmed.get(..3)?.eq_ignore_ascii_case("use") {
        return None;
    }
    let after_use = &trimmed[3..];
    let first_ch = after_use.chars().next()?;
    if !first_ch.is_whitespace() {
        return None;
    }
    let rest = after_use.trim_start();
    if let Some(after_open) = rest.strip_prefix('[') {
        let close = after_open.find(']')?;
        if close == 0 {
            return None;
        }
        let name = after_open[..close].trim_matches('[').trim_matches(']');
        Some((name.to_string(), &after_open[close + 1..]))
    } else {
        let ident_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if ident_len == 0 {
            return None;
        }
        Some((rest[..ident_len].to_string(), &rest[ident_len..]))
    }
}

pub(crate) fn parse_simple_use_database(sql: &str) -> Option<String> {
    let (db, tail) = parse_use_prefix(sql)?;
    let tail = tail.trim();
    if tail.is_empty() || tail == ";" {
        Some(db)
    } else {
        None
    }
}

pub(crate) fn extract_leading_use_database(sql: &str) -> Option<String> {
    let (db, tail) = parse_use_prefix(sql)?;
    if tail.trim_start().starts_with(';') {
        Some(db)
    } else {
        None
    }
}

pub(crate) fn is_ssms_contained_auth_probe(sql: &str) -> bool {
    let normalized = normalize_whitespace_lower(sql);
    normalized.contains("if (db_id() = 1)")
        && normalized.contains("authenticating_database_id")
        && normalized.contains("sys.dm_exec_sessions")
        && normalized.contains("@@spid")
}

pub(crate) fn is_sysdac_instances_probe(sql: &str) -> bool {
    let normalized = normalize_whitespace_lower(sql);
    normalized == "select case when object_id('dbo.sysdac_instances') is not null then 1 else 0 end"
}

fn normalize_whitespace_lower(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_use_database_matches_plain_bracketed_case_and_whitespace() {
        assert_eq!(parse_simple_use_database("USE master"), Some("master".into()));
        assert_eq!(parse_simple_use_database("  use   My_Db_01 ;  "), Some("My_Db_01".into()));
        assert_eq!(parse_simple_use_database("UsE\n\t[App-Prod 2026];"), Some("App-Prod 2026".into()));
        assert_eq!(parse_simple_use_database("USE [ShopDb]"), Some("ShopDb".into()));
        assert_eq!(parse_simple_use_database("USE [db.with.dots] ;"), Some("db.with.dots".into()));
    }

    #[test]
    fn parse_simple_use_database_rejects_multi_statement_and_invalid_syntax() {
        assert_eq!(parse_simple_use_database("USE master; SELECT 1;"), None);
        assert_eq!(parse_simple_use_database("USE master;;"), None);
        assert_eq!(parse_simple_use_database("USE []"), None);
        assert_eq!(parse_simple_use_database("USE [unclosed"), None);
        assert_eq!(parse_simple_use_database("USER master"), None);
        assert_eq!(parse_simple_use_database("USE"), None);
        assert_eq!(parse_simple_use_database("USE   "), None);
        assert_eq!(parse_simple_use_database("USE bad-name"), None);
        assert_eq!(parse_simple_use_database("SELECT 1"), None);
    }

    #[test]
    fn extract_leading_use_database_requires_semicolon_and_allows_trailing_sql() {
        assert_eq!(
            extract_leading_use_database("USE [AppDb]; SELECT * FROM dbo.Users;"),
            Some("AppDb".into())
        );
        assert_eq!(
            extract_leading_use_database("  use\n  Sales_01  ;\nCREATE TABLE T (Id INT);"),
            Some("Sales_01".into())
        );
        assert_eq!(extract_leading_use_database("USE master;"), Some("master".into()));
        // Without semicolon must return None (matches original `^\s*use\s+(...)\s*;`)
        assert_eq!(extract_leading_use_database("USE master"), None);
        assert_eq!(extract_leading_use_database("USE master SELECT 1"), None);
        assert_eq!(extract_leading_use_database("SELECT 1; USE master;"), None);
        assert_eq!(extract_leading_use_database("USE []; SELECT 1;"), None);
    }
}
