//! Startup SQL seeding (`--init-sql <file|dir>`) and environment-variable config helpers.

use std::path::{Path, PathBuf};

use tsql_lite_core::{SessionManager, StatementExecutor};

/// Parses a boolean environment variable value (`1`/`true`/`yes`/`on` vs `0`/`false`/`no`/`off`).
pub fn parse_env_bool(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Collects `.sql` files from a single file path or a directory (sorted lexicographically).
pub fn collect_init_sql_files(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if path.is_dir() {
        let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("sql"))
            })
            .collect();
        files.sort();
        return Ok(files);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("init-sql path does not exist: {}", path.display()),
    ))
}

/// Splits a SQL script on standalone `GO` batch separator lines (case-insensitive,
/// ignoring leading/trailing whitespace and respecting `--` comments, `/* */` comments,
/// and single-quoted string literals).
pub fn split_go_batches(script: &str) -> Vec<String> {
    let mut batches = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_block_comment = false;

    for raw_line in script.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !in_single_quote && !in_block_comment && is_go_separator(line) {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                batches.push(trimmed.to_string());
            }
            current.clear();
            continue;
        }

        // Track multi-line quote and block-comment state across lines.
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_block_comment {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 2;
                    continue;
                }
                i += 1;
            } else if in_single_quote {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    in_single_quote = false;
                }
                i += 1;
            } else if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
                break; // rest of line is a line comment
            } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
            } else if bytes[i] == b'\'' {
                in_single_quote = true;
                i += 1;
            } else {
                i += 1;
            }
        }

        current.push_str(line);
        current.push('\n');
    }

    let trimmed = current.trim();
    if !trimmed.is_empty() {
        batches.push(trimmed.to_string());
    }
    batches
}

fn is_go_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.eq_ignore_ascii_case("GO") {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("GO").or_else(|| trimmed.strip_prefix("go")).or_else(|| trimmed.strip_prefix("Go")).or_else(|| trimmed.strip_prefix("gO")) {
        let rest = rest.trim_start();
        if let Some(comment_idx) = rest.find("--") {
            let before = rest[..comment_idx].trim();
            return before.is_empty();
        }
        return rest.is_empty();
    }
    false
}

/// Executes every `.sql` file in `path` (or the single file itself) against `db`.
pub fn run_init_sql<D>(db: &D, path: &Path) -> Result<usize, String>
where
    D: SessionManager + StatementExecutor,
{
    let files = collect_init_sql_files(path).map_err(|e| format!("init-sql error: {e}"))?;
    let session_id = db.create_session();
    let mut batches_run = 0usize;

    let res = (|| -> Result<(), String> {
        for file in &files {
            log::info!("Running init-sql file: {}", file.display());
            let sql = std::fs::read_to_string(file)
                .map_err(|e| format!("Failed to read {}: {e}", file.display()))?;
            for (idx, batch) in split_go_batches(&sql).into_iter().enumerate() {
                db.execute_session_batch_sql(session_id, &batch)
                    .map_err(|e| {
                        format!(
                            "init-sql failed in {} (batch {}): {e}",
                            file.display(),
                            idx + 1
                        )
                    })?;
                batches_run += 1;
            }
        }
        Ok(())
    })();

    let _ = db.close_session(session_id);
    res?;
    Ok(batches_run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_bool_accepts_standard_truthy_values() {
        for v in ["1", "true", "TRUE", "Yes", "on", " ON "] {
            assert!(parse_env_bool(v), "expected truthy for {v:?}");
        }
        for v in ["", "0", "false", "no", "off", "random"] {
            assert!(!parse_env_bool(v), "expected falsy for {v:?}");
        }
    }

    #[test]
    fn split_go_batches_ignores_go_inside_strings_and_comments() {
        let script = "\
CREATE TABLE dbo.T (Id INT, Txt NVARCHAR(100));
GO
INSERT INTO dbo.T VALUES (1, 'hello\nGO\nworld');
/*
GO
*/
-- GO
GO -- end of insert batch
SELECT * FROM dbo.T;
";
        let batches = split_go_batches(script);
        assert_eq!(batches.len(), 3);
        assert!(batches[0].starts_with("CREATE TABLE"));
        assert!(batches[1].contains("'hello\nGO\nworld'"));
        assert_eq!(batches[2], "SELECT * FROM dbo.T;");
    }

    #[test]
    fn collect_init_sql_files_sorts_directory_and_filters_sql_ext() {
        let dir = std::env::temp_dir().join(format!("tsql_lite_init_sql_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("02_seed.sql"), "SELECT 2").unwrap();
        std::fs::write(dir.join("01_schema.SQL"), "SELECT 1").unwrap();
        std::fs::write(dir.join("README.txt"), "ignore").unwrap();

        let files = collect_init_sql_files(&dir).unwrap();
        let names: Vec<_> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, vec!["01_schema.SQL", "02_seed.sql"]);

        let single = collect_init_sql_files(&dir.join("02_seed.sql")).unwrap();
        assert_eq!(single.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
