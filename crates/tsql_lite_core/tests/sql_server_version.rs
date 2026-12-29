use tsql_lite_core::types::Value;
use tsql_lite_core::{parse_batch, Engine, QueryResult, SqlServerVersion};

fn query(engine: &Engine, sql: &str) -> QueryResult {
    let stmts = parse_batch(sql).expect("parse batch");
    engine
        .execute_batch(stmts)
        .expect("exec batch")
        .expect("result")
}

fn err_number(engine: &Engine, sql: &str) -> i32 {
    let stmts = parse_batch(sql).expect("parse batch");
    engine
        .execute_batch(stmts)
        .expect_err("expected error")
        .number()
}

#[test]
fn unified_version_identity_across_surfaces() {
    for (
        ver,
        expected_major,
        expected_prod,
        expected_build,
        expected_year,
        expected_ms_ver,
        expected_res_ver,
        expected_db_ver,
        expected_msver_int,
        expected_file_ver,
        expected_compat,
    ) in [
        (
            SqlServerVersion::Sql2019,
            "15",
            "15.0.2000.5",
            "2000",
            "2019",
            0x0F00_07D0i32,
            "15.00.2000",
            904i32,
            983_040i32,
            "2019.0150.2000.05",
            150u8,
        ),
        (
            SqlServerVersion::Sql2022,
            "16",
            "16.0.1000.6",
            "1000",
            "2022",
            0x1000_03E8i32,
            "16.00.1000",
            957i32,
            1_048_576i32,
            "2022.0160.1000.06",
            160u8,
        ),
        (
            SqlServerVersion::Sql2025,
            "17",
            "17.0.1000.0",
            "1000",
            "2025",
            0x1100_03E8i32,
            "17.00.1000",
            998i32,
            1_114_112i32,
            "2025.0170.1000.00",
            170u8,
        ),
    ] {
        let engine = Engine::with_version(ver);
        let r = query(
            &engine,
            "SELECT @@VERSION,
                    SERVERPROPERTY('PRODUCTVERSION'),
                    SERVERPROPERTY('PRODUCTMAJORVERSION'),
                    SERVERPROPERTY('PRODUCTBUILD'),
                    SERVERPROPERTY('RESOURCEVERSION'),
                    @@MICROSOFTVERSION,
                    DATABASEPROPERTYEX('master', 'CompatibilityLevel'),
                    DATABASEPROPERTYEX('master', 'Version'),
                    DATABASEPROPERTYEX('master', 'Recovery'),
                    DATABASEPROPERTYEX('model', 'Recovery'),
                    DATABASEPROPERTYEX('msdb', 'Recovery');",
        );
        let v_str = r.rows[0][0].to_string_value();
        assert!(v_str.contains(expected_year), "expected {expected_year} in {v_str}");
        assert!(v_str.contains(expected_prod), "expected {expected_prod} in {v_str}");
        assert_eq!(r.rows[0][1], Value::NVarChar(expected_prod.into()));
        assert_eq!(r.rows[0][2], Value::NVarChar(expected_major.into()));
        assert_eq!(r.rows[0][3], Value::NVarChar(expected_build.into()));
        assert_eq!(r.rows[0][4], Value::NVarChar(expected_res_ver.into()));
        assert_eq!(r.rows[0][5], Value::Int(expected_ms_ver));
        assert_eq!(r.rows[0][6], Value::Int(expected_compat as i32));
        assert_eq!(r.rows[0][7], Value::Int(expected_db_ver));
        assert_eq!(r.rows[0][8], Value::NVarChar("SIMPLE".into()));
        assert_eq!(r.rows[0][9], Value::NVarChar("FULL".into()));
        assert_eq!(r.rows[0][10], Value::NVarChar("SIMPLE".into()));

        // sys.databases & sys.sysdatabases report consistent compat + internal DB version.
        let sysdb = query(
            &engine,
            "SELECT compatibility_level FROM sys.databases WHERE name = 'master';",
        );
        assert_eq!(sysdb.rows[0][0], Value::TinyInt(expected_compat));
        let legacydb = query(
            &engine,
            "SELECT cmptlevel, version FROM sys.sysdatabases WHERE name = 'master';",
        );
        assert_eq!(legacydb.rows[0][0], Value::TinyInt(expected_compat));
        assert_eq!(legacydb.rows[0][1], Value::Int(expected_db_ver));

        // sp_server_info DBMS_VER.
        let info = query(&engine, "EXEC sp_server_info;");
        let dbms_ver = info
            .rows
            .iter()
            .find(|row| row[1].to_string_value() == "DBMS_VER")
            .expect("DBMS_VER row");
        assert!(
            dbms_ver[2].to_string_value().contains(expected_year),
            "DBMS_VER mismatch: {:?}",
            dbms_ver[2]
        );
        assert!(
            dbms_ver[2].to_string_value().contains(expected_prod),
            "DBMS_VER product mismatch: {:?}",
            dbms_ver[2]
        );

        // xp_msver ProductVersion, Language & FileVersion.
        let msver = query(
            &engine,
            "EXEC master.dbo.xp_msver N'ProductVersion', N'Language', N'FileVersion';",
        );
        assert_eq!(msver.rows[0][2], Value::Int(expected_msver_int));
        assert_eq!(msver.rows[0][3], Value::NVarChar(expected_prod.into()));
        assert_eq!(msver.rows[1][3], Value::NVarChar("English".into()));
        assert_eq!(msver.rows[2][3], Value::NVarChar(expected_file_ver.into()));

        // SERVERPROPERTY('EDITION') reflects SQL Server 2025 rename.
        let expected_edition = match ver {
            SqlServerVersion::Sql2019 | SqlServerVersion::Sql2022 => "Developer Edition (64-bit)",
            SqlServerVersion::Sql2025 => "Enterprise Developer Edition (64-bit)",
        };
        let ed = query(&engine, "SELECT SERVERPROPERTY('EDITION');");
        assert_eq!(ed.rows[0][0], Value::NVarChar(expected_edition.into()));

        // sp_msgetversion returns 3 unnamed columns: (version, 1, 3).
        let msgv = query(&engine, "EXEC master.dbo.sp_msgetversion;");
        assert_eq!(msgv.columns.len(), 3);
        assert_eq!(msgv.rows[0][0], Value::NVarChar(expected_prod.into()));
        assert_eq!(msgv.rows[0][1], Value::Int(1));
        assert_eq!(msgv.rows[0][2], Value::Int(3));

        // sp_helpdb reflects real options + internal DB version + user databases.
        query(
            &engine,
            "CREATE DATABASE AppDb; ALTER DATABASE AppDb SET COMPATIBILITY_LEVEL = 130; SELECT 1;",
        );
        let prop_ex = query(
            &engine,
            "SELECT DATABASEPROPERTYEX('AppDb', 'CompatibilityLevel');",
        );
        assert_eq!(prop_ex.rows[0][0], Value::Int(130));
        let help_master = query(&engine, "EXEC sp_helpdb N'master';");
        assert_eq!(help_master.rows[0][6], Value::TinyInt(expected_compat));
        let master_status = help_master.rows[0][5].to_string_value();
        assert!(
            master_status.contains("Recovery=SIMPLE"),
            "expected Recovery=SIMPLE in {master_status}"
        );
        assert!(
            master_status.contains(&format!("Version={expected_db_ver}")),
            "expected Version={expected_db_ver} in {master_status}"
        );
        let help_app = query(&engine, "EXEC sp_helpdb N'AppDb';");
        assert_eq!(help_app.rows.len(), 1);
        assert_eq!(help_app.rows[0][6], Value::TinyInt(130));
        assert_eq!(help_app.rows[0][1], Value::NVarChar("     16.00 MB".into()));

        // sp_helpdb with no args sorts by name.
        let help_all = query(&engine, "EXEC sp_helpdb;");
        let names: Vec<String> = help_all
            .rows
            .iter()
            .map(|r| r[0].to_string_value().to_ascii_lowercase())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "sp_helpdb must order by dbname");

        // sp_helpdb N'master' emits 2 result sets (summary + 8-column sp_helpfile).
        let help_sets = engine
            .execute_batch_all_results(parse_batch("EXEC sp_helpdb N'master';").expect("parse"))
            .expect("collect sp_helpdb");
        assert_eq!(help_sets.len(), 2);
        assert_eq!(
            help_sets[1].columns,
            vec!["name", "fileid", "filename", "filegroup", "size", "maxsize", "growth", "usage"]
        );
        assert_eq!(help_sets[1].rows.len(), 2);
        assert_eq!(help_sets[1].rows[0][3], Value::NVarChar("PRIMARY".into()));
        assert_eq!(help_sets[1].rows[0][4], Value::NVarChar("8192 KB".into()));
        assert_eq!(help_sets[1].rows[0][5], Value::NVarChar("Unlimited".into()));
        assert_eq!(help_sets[1].rows[0][6], Value::NVarChar("10%".into()));
        assert_eq!(help_sets[1].rows[0][7], Value::VarChar("data only".into()));
        assert_eq!(help_sets[1].rows[1][3], Value::Null);
        assert_eq!(help_sets[1].rows[1][5], Value::NVarChar("2147483648 KB".into()));
        assert_eq!(help_sets[1].rows[1][7], Value::VarChar("log only".into()));

        // Standalone sp_helpfile uses the same 8-column shape (default session DB is master).
        let hf = query(&engine, "EXEC sp_helpfile;");
        assert_eq!(
            hf.columns,
            vec!["name", "fileid", "filename", "filegroup", "size", "maxsize", "growth", "usage"]
        );
        assert_eq!(hf.rows[0][0], Value::NVarChar("master".into()));
        assert_eq!(hf.rows[0][6], Value::NVarChar("10%".into()));

        // On a user database, sp_helpfile reports user DB files with 65536 KB growth.
        let hf_app = query(&engine, "USE AppDb; EXEC sp_helpfile;");
        assert_eq!(hf_app.rows[0][0], Value::NVarChar("AppDb".into()));
        assert_eq!(hf_app.rows[0][6], Value::NVarChar("65536 KB".into()));
        query(&engine, "USE master; SELECT 1;");

        // ShowPlanXML Build reflects major version.
        let plan_sid = engine.create_session();
        engine
            .execute_session_batch_sql(plan_sid, "SET SHOWPLAN_XML ON;")
            .expect("showplan on");
        let plan = engine
            .execute_session_batch_sql(plan_sid, "SELECT 1;")
            .expect("showplan select")
            .expect("showplan result");
        let xml = plan.rows[0][0].to_string_value();
        assert!(
            xml.contains(&format!(r#"Build="{expected_major}.0.0.0""#)),
            "expected Build={expected_major}.0.0.0 in {xml}"
        );
        engine
            .execute_session_batch_sql(plan_sid, "SET SHOWPLAN_XML OFF;")
            .expect("showplan off");

        // @@OPTIONS returns real non-zero bitmask in scalar expression position too.
        let opts = query(&engine, "SELECT @@OPTIONS + 0;");
        let bits = opts.rows[0][0].to_integer_i64().expect("int options");
        assert_ne!(bits, 0);
    }
}

#[test]
fn compatibility_level_validated_with_msg_15048() {
    let e19 = Engine::with_version(SqlServerVersion::Sql2019);
    query(&e19, "CREATE DATABASE AppDb; SELECT 1;");
    let r = query(
        &e19,
        "SELECT compatibility_level FROM sys.databases WHERE name = 'AppDb';",
    );
    assert_eq!(r.rows[0][0], Value::TinyInt(150));
    query(&e19, "ALTER DATABASE AppDb SET COMPATIBILITY_LEVEL = 140; SELECT 1;");
    assert_eq!(
        err_number(&e19, "ALTER DATABASE AppDb SET COMPATIBILITY_LEVEL = 160;"),
        15048
    );

    let forked = e19.fork_isolated();
    assert_eq!(forked.sql_version(), SqlServerVersion::Sql2019);
    assert_eq!(
        err_number(&forked, "ALTER DATABASE AppDb SET COMPATIBILITY_LEVEL = 160;"),
        15048
    );

    let e22 = Engine::with_version(SqlServerVersion::Sql2022);
    assert_eq!(e22.sql_version(), SqlServerVersion::Sql2022);
    query(&e22, "CREATE DATABASE AppDb; ALTER DATABASE AppDb SET COMPATIBILITY_LEVEL = 160; SELECT 1;");
    assert_eq!(
        err_number(&e22, "ALTER DATABASE AppDb SET COMPATIBILITY_LEVEL = 170;"),
        15048
    );

    let e25 = Engine::with_version(SqlServerVersion::Sql2025);
    query(&e25, "CREATE DATABASE AppDb; ALTER DATABASE AppDb SET COMPATIBILITY_LEVEL = 170; SELECT 1;");
    let r25 = query(
        &e25,
        "SELECT compatibility_level FROM sys.databases WHERE name = 'AppDb';",
    );
    assert_eq!(r25.rows[0][0], Value::TinyInt(170));
}

#[test]
fn version_gating_2019_2022_2025() {
    let e19 = Engine::with_version(SqlServerVersion::Sql2019);
    for sql in [
        "SELECT DATETRUNC(day, GETDATE());",
        "SELECT DATE_BUCKET(day, 1, GETDATE());",
        "SELECT BIT_COUNT(7);",
        "SELECT GET_BIT(7, 0);",
        "SELECT SET_BIT(0, 1);",
        "SELECT LEFT_SHIFT(1, 2);",
        "SELECT RIGHT_SHIFT(4, 1);",
        "SELECT GREATEST(1, 2);",
        "SELECT LEAST(1, 2);",
        "SELECT JSON_PATH_EXISTS('{\"a\":1}', '$.a');",
        "SELECT JSON_ARRAY(1, 2);",
        "SELECT JSON_OBJECT('a': 1);",
        "SELECT CURRENT_TIMEZONE_ID();",
        "SELECT REGEXP_LIKE('a', 'a');",
        "SELECT EDIT_DISTANCE('a', 'b');",
        "SELECT UNISTR(N'A');",
        "SELECT JSON_CONTAINS('{\"a\":1}', 1, '$.a');",
        "SELECT VECTOR_DISTANCE('cosine', '[1]', '[1]');",
        "SELECT CURRENT_DATE;",
        "SELECT CURRENT_TIME;",
    ] {
        assert_eq!(err_number(&e19, sql), 195, "expected Msg 195 for {sql}");
    }
    assert_eq!(err_number(&e19, "SELECT ISJSON('{}', 'OBJECT');"), 174);
    assert_eq!(err_number(&e19, "SELECT LTRIM('xxa', 'x');"), 174);
    assert_eq!(err_number(&e19, "SELECT RTRIM('axx', 'x');"), 174);
    assert_eq!(err_number(&e19, "SELECT * FROM GENERATE_SERIES(1, 3);"), 208);
    assert_eq!(
        err_number(&e19, "SELECT * FROM STRING_SPLIT('a,b', ',', 1);"),
        8144
    );
    // Leak 1 & 2: version-gated aggregates.
    assert_eq!(
        err_number(
            &e19,
            "SELECT JSON_OBJECTAGG(k:v) FROM (VALUES ('a', 1)) t(k, v);"
        ),
        195
    );
    assert_eq!(
        err_number(&e19, "SELECT JSON_ARRAYAGG(x) FROM (VALUES (1)) t(x);"),
        195
    );
    assert_eq!(
        err_number(
            &e19,
            "SELECT APPROX_PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY x) FROM (VALUES (1)) t(x);"
        ),
        10757
    );
    assert_eq!(
        err_number(
            &e19,
            "SELECT APPROX_PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY x) FROM (VALUES (1)) t(x);"
        ),
        10757
    );
    // Leak 3: VECTOR(n) type.
    assert_eq!(err_number(&e19, "SELECT CAST('[1,2]' AS VECTOR(2));"), 243);
    assert_eq!(err_number(&e19, "DECLARE @v VECTOR(2);"), 2715);
    assert_eq!(err_number(&e19, "CREATE TABLE #tv (v VECTOR(2));"), 2715);
    assert_eq!(
        err_number(&e19, "CREATE TABLE #t2 (id INT); ALTER TABLE #t2 ADD v VECTOR(2);"),
        2715
    );
    // Leak 4: named WINDOW and IGNORE/RESPECT NULLS.
    assert_eq!(
        err_number(
            &e19,
            "SELECT ROW_NUMBER() OVER w FROM (VALUES (1)) t(x) WINDOW w AS (ORDER BY x);"
        ),
        102
    );
    assert_eq!(
        err_number(
            &e19,
            "SELECT FIRST_VALUE(x) IGNORE NULLS OVER (ORDER BY x) FROM (VALUES (1)) t(x);"
        ),
        10753
    );
    assert_eq!(
        err_number(
            &e19,
            "SELECT FIRST_VALUE(x) RESPECT NULLS OVER (ORDER BY x) FROM (VALUES (1)) t(x);"
        ),
        10753
    );
    // Leak 5: TRIM comma 2-arg and LEADING/TRAILING/BOTH mode keywords.
    assert_eq!(err_number(&e19, "SELECT TRIM('xxa', 'x');"), 174);
    assert_eq!(err_number(&e19, "SELECT TRIM(LEADING 'x' FROM 'xxa');"), 102);
    assert_eq!(err_number(&e19, "SELECT TRIM(TRAILING 'x' FROM 'axx');"), 102);
    assert_eq!(err_number(&e19, "SELECT TRIM(BOTH 'x' FROM 'xax');"), 102);
    // 2019-supported forms still succeed (including TRIM(chars FROM target) from SQL 2017+).
    assert_eq!(query(&e19, "SELECT ISJSON('{}');").rows[0][0], Value::Int(1));
    assert_eq!(
        query(&e19, "SELECT TRIM('x' FROM 'xxa');").rows[0][0],
        Value::VarChar("a".into())
    );
    assert_eq!(
        query(&e19, "SELECT LTRIM('  a');").rows[0][0],
        Value::VarChar("a".into())
    );
    assert_eq!(
        query(&e19, "SELECT * FROM STRING_SPLIT('a,b', ',');").rows.len(),
        2
    );

    // Default engine is Sql2022: 2022 features pass, 2025-only built-ins/aggs/types fail.
    let e22 = Engine::new();
    assert_eq!(e22.sql_version(), SqlServerVersion::Sql2022);
    assert_eq!(query(&e22, "SELECT GREATEST(1, 5, 2);").rows[0][0], Value::Int(5));
    assert_eq!(
        query(&e22, "SELECT * FROM GENERATE_SERIES(1, 3);").rows.len(),
        3
    );
    assert_eq!(
        query(&e22, "SELECT ISJSON('{}', 'OBJECT');").rows[0][0],
        Value::Int(1)
    );
    assert_eq!(
        query(&e22, "SELECT * FROM STRING_SPLIT('a,b', ',', 1);").rows.len(),
        2
    );
    assert_eq!(
        query(&e22, "SELECT TRIM(LEADING 'x' FROM 'xxa');").rows[0][0],
        Value::VarChar("a".into())
    );
    assert_eq!(
        query(
            &e22,
            "SELECT ROW_NUMBER() OVER w FROM (VALUES (1)) t(x) WINDOW w AS (ORDER BY x);"
        )
        .rows[0][0],
        Value::Int(1)
    );
    assert_eq!(err_number(&e22, "SELECT REGEXP_LIKE('a', 'a');"), 195);
    assert_eq!(err_number(&e22, "SELECT EDIT_DISTANCE('a', 'b');"), 195);
    assert_eq!(err_number(&e22, "SELECT UNISTR(N'A');"), 195);
    assert_eq!(err_number(&e22, "SELECT JSON_CONTAINS('{\"a\":1}', 1, '$.a');"), 195);
    assert_eq!(err_number(&e22, "SELECT VECTOR_DISTANCE('cosine', '[1]', '[1]');"), 195);
    assert_eq!(
        err_number(
            &e22,
            "SELECT JSON_OBJECTAGG(k:v) FROM (VALUES ('a', 1)) t(k, v);"
        ),
        195
    );
    assert_eq!(
        err_number(&e22, "SELECT JSON_ARRAYAGG(x) FROM (VALUES (1)) t(x);"),
        195
    );
    assert_eq!(err_number(&e22, "SELECT CAST('[1,2]' AS VECTOR(2));"), 243);
    assert_eq!(err_number(&e22, "CREATE TABLE #tv (v VECTOR(2));"), 2715);

    // Sql2025 enables everything.
    let e25 = Engine::with_version(SqlServerVersion::Sql2025);
    assert_eq!(
        query(&e25, "SELECT REGEXP_LIKE('abc', '^a');").rows[0][0],
        Value::Bit(true)
    );
    assert_eq!(
        query(&e25, "SELECT EDIT_DISTANCE('abc', 'abd');").rows[0][0],
        Value::Int(1)
    );
    assert_eq!(
        query(&e25, "SELECT CAST('[1,2]' AS VECTOR(2));").rows[0][0].to_string_value(),
        "[1,2]"
    );
    assert_eq!(
        query(
            &e25,
            "SELECT JSON_OBJECTAGG(k:v) FROM (VALUES ('a', 1)) t(k, v);"
        )
        .rows[0][0]
        .to_string_value(),
        "{\"a\":1}"
    );
}
