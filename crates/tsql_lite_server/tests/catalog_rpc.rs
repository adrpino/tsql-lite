use tsql_lite_core::Database;
use tsql_lite_server::{ServerConfig, TdsServer};
use tiberius::{Client, Config, Row};
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncWriteCompatExt;

fn row_to_strings(row: &Row) -> Vec<String> {
    (0..row.len())
        .map(|i| {
            if let Ok(Some(v)) = row.try_get::<&str, _>(i) {
                return v.to_string();
            }
            if let Ok(Some(v)) = row.try_get::<i32, _>(i) {
                return v.to_string();
            }
            if let Ok(Some(v)) = row.try_get::<i64, _>(i) {
                return v.to_string();
            }
            if let Ok(Some(v)) = row.try_get::<i16, _>(i) {
                return v.to_string();
            }
            if let Ok(Some(v)) = row.try_get::<u8, _>(i) {
                return v.to_string();
            }
            if let Ok(Some(v)) = row.try_get::<f64, _>(i) {
                return v.to_string();
            }
            "NULL".to_string()
        })
        .collect()
}

async fn start_server() -> u16 {
    tsql_lite_server::logging::init_test_logger(&[]);

    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        auth: None,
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

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    port
}

async fn connect(port: u16) -> Client<tokio_util::compat::Compat<TcpStream>> {
    let mut config = Config::new();
    config.host("127.0.0.1");
    config.port(port);
    config.trust_cert();
    config.encryption(tiberius::EncryptionLevel::NotSupported);

    let tcp = TcpStream::connect(config.get_addr()).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    Client::connect(config, tcp.compat_write()).await.unwrap()
}

#[tokio::test]
async fn test_sys_tables_query() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.TestSpTables', 'U') IS NOT NULL DROP TABLE dbo.TestSpTables",
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            "CREATE TABLE dbo.TestSpTables (Id INT, Name NVARCHAR(100))",
            &[],
        )
        .await
        .unwrap();

    let stream = client
        .query(
            "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_NAME LIKE 'TestSpTables'",
            &[],
        )
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert!(
        !rows.is_empty(),
        "Should find TestSpTables in INFORMATION_SCHEMA"
    );
    let row = row_to_strings(&rows[0]);
    println!("TABLE_NAME: {}", row[0]);
    assert_eq!(row[0], "TestSpTables");

    client
        .execute("DROP TABLE dbo.TestSpTables", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_sys_columns_query() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.TestSpCols', 'U') IS NOT NULL DROP TABLE dbo.TestSpCols",
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            "CREATE TABLE dbo.TestSpCols (Id INT, Name NVARCHAR(50), Price DECIMAL(10,2))",
            &[],
        )
        .await
        .unwrap();

    let stream = client
        .query("SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = 'TestSpCols' ORDER BY ORDINAL_POSITION", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert_eq!(rows.len(), 3);

    let row0 = row_to_strings(&rows[0]);
    assert_eq!(row0[0], "Id");

    let row1 = row_to_strings(&rows[1]);
    assert_eq!(row1[0], "Name");

    let row2 = row_to_strings(&rows[2]);
    assert_eq!(row2[0], "Price");

    client
        .execute("DROP TABLE dbo.TestSpCols", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_sys_key_column_usage() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.TestPkeys', 'U') IS NOT NULL DROP TABLE dbo.TestPkeys",
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            "CREATE TABLE dbo.TestPkeys (Id INT PRIMARY KEY, Name NVARCHAR(50))",
            &[],
        )
        .await
        .unwrap();

    let stream = client
        .query("SELECT COLUMN_NAME, ORDINAL_POSITION FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE WHERE TABLE_NAME = 'TestPkeys' ORDER BY ORDINAL_POSITION", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert!(!rows.is_empty(), "Should find primary key column");
    let row = row_to_strings(&rows[0]);
    assert_eq!(row[0], "Id");
    assert_eq!(row[1], "1");

    client
        .execute("DROP TABLE dbo.TestPkeys", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_sys_parameters_query() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.TestProc', 'P') IS NOT NULL DROP PROCEDURE dbo.TestProc",
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            "CREATE PROCEDURE dbo.TestProc @Id INT, @Name NVARCHAR(100) AS SELECT @Id, @Name",
            &[],
        )
        .await
        .unwrap();

    let stream = client
        .query("SELECT PARAMETER_NAME FROM INFORMATION_SCHEMA.PARAMETERS WHERE SPECIFIC_NAME = 'TestProc' ORDER BY ORDINAL_POSITION", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert!(!rows.is_empty(), "Should find procedure parameters");
    assert_eq!(rows.len(), 2);

    let row0 = row_to_strings(&rows[0]);
    assert!(row0[0].starts_with("@Id"));

    let row1 = row_to_strings(&rows[1]);
    assert!(row1[0].starts_with("@Name"));

    client
        .execute("DROP PROCEDURE dbo.TestProc", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_sp_tables_via_query() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.TablesQueryTest', 'U') IS NOT NULL DROP TABLE dbo.TablesQueryTest",
            &[],
        )
        .await
        .unwrap();
    client
        .execute("CREATE TABLE dbo.TablesQueryTest (Id INT)", &[])
        .await
        .unwrap();

    let stream = client
        .query("SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_NAME LIKE 'TablesQueryTest' AND TABLE_SCHEMA = 'dbo'", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert!(!rows.is_empty());
    let row = row_to_strings(&rows[0]);
    assert_eq!(row[1], "TablesQueryTest");
    assert_eq!(row[2], "BASE TABLE");

    client
        .execute("DROP TABLE dbo.TablesQueryTest", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_sp_columns_via_query() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.ColumnsQueryTest', 'U') IS NOT NULL DROP TABLE dbo.ColumnsQueryTest",
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            "CREATE TABLE dbo.ColumnsQueryTest (Id INT, Name VARCHAR(50))",
            &[],
        )
        .await
        .unwrap();

    let stream = client
        .query("SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, ORDINAL_POSITION, DATA_TYPE FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = 'ColumnsQueryTest' ORDER BY ORDINAL_POSITION", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert_eq!(rows.len(), 2);

    let row0 = row_to_strings(&rows[0]);
    assert_eq!(row0[2], "Id");

    let row1 = row_to_strings(&rows[1]);
    assert_eq!(row1[2], "Name");

    client
        .execute("DROP TABLE dbo.ColumnsQueryTest", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_sp_pkeys_via_query() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.PkeysQueryTest', 'U') IS NOT NULL DROP TABLE dbo.PkeysQueryTest",
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            "CREATE TABLE dbo.PkeysQueryTest (Id1 INT, Id2 INT, Name NVARCHAR(50), PRIMARY KEY (Id1, Id2))",
            &[],
        )
        .await
        .unwrap();

    let stream = client
        .query("SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, ORDINAL_POSITION FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE WHERE TABLE_NAME = 'PkeysQueryTest' AND CONSTRAINT_NAME LIKE 'PK%' ORDER BY ORDINAL_POSITION", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert_eq!(rows.len(), 2);

    let row0 = row_to_strings(&rows[0]);
    assert_eq!(row0[2], "Id1");
    assert_eq!(row0[3], "1");

    let row1 = row_to_strings(&rows[1]);
    assert_eq!(row1[2], "Id2");
    assert_eq!(row1[3], "2");

    client
        .execute("DROP TABLE dbo.PkeysQueryTest", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_table_without_pk() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.NoPkTest', 'U') IS NOT NULL DROP TABLE dbo.NoPkTest",
            &[],
        )
        .await
        .unwrap();
    client
        .execute("CREATE TABLE dbo.NoPkTest (Id INT, Name NVARCHAR(50))", &[])
        .await
        .unwrap();

    let stream = client
        .query("SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE WHERE TABLE_NAME = 'NoPkTest'", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert!(
        rows.is_empty(),
        "Table without PK should return no key columns"
    );

    client
        .execute("DROP TABLE dbo.NoPkTest", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn test_schema_filter() {
    let port = start_server().await;
    let mut client = connect(port).await;

    client
        .execute(
            "IF OBJECT_ID('dbo.SchemaTest', 'U') IS NOT NULL DROP TABLE dbo.SchemaTest",
            &[],
        )
        .await
        .unwrap();
    client
        .execute("CREATE TABLE dbo.SchemaTest (Id INT)", &[])
        .await
        .unwrap();

    let stream = client
        .query("SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA = 'dbo' AND TABLE_NAME = 'SchemaTest'", &[])
        .await
        .unwrap();
    let rows: Vec<Row> = stream.into_first_result().await.unwrap();

    assert!(!rows.is_empty());
    let row = row_to_strings(&rows[0]);
    assert_eq!(row[0], "SchemaTest");

    client
        .execute("DROP TABLE dbo.SchemaTest", &[])
        .await
        .unwrap();
}

fn build_rpc_catalog_packet(proc_name: &str, params: &[(&str, Option<&str>)]) -> Vec<u8> {
    let mut frame = Vec::new();
    frame.extend_from_slice(&4u32.to_le_bytes()); // ALL_HEADERS total length
    let name_u16: Vec<u16> = proc_name.encode_utf16().collect();
    frame.extend_from_slice(&(name_u16.len() as u16).to_le_bytes());
    for u in name_u16 {
        frame.extend_from_slice(&u.to_le_bytes());
    }
    frame.extend_from_slice(&0u16.to_le_bytes()); // OptionFlags

    for (pname, val) in params {
        let p_u16: Vec<u16> = pname.encode_utf16().collect();
        frame.push(p_u16.len() as u8);
        for u in p_u16 {
            frame.extend_from_slice(&u.to_le_bytes());
        }
        frame.push(0x00); // status flags
        frame.push(0xE7); // NVARCHARTYPE
        frame.extend_from_slice(&4000u16.to_le_bytes()); // max_len
        frame.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]); // collation
        match val {
            None => frame.extend_from_slice(&0xFFFFu16.to_le_bytes()),
            Some(s) => {
                let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
                frame.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                frame.extend_from_slice(&bytes);
            }
        }
    }
    frame
}

fn encode_tds_password(password: &str) -> Vec<u8> {
    password
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .map(|b| (((b & 0x0F) << 4) | ((b & 0xF0) >> 4)) ^ 0xA5)
        .collect()
}

fn build_login7_packet(tds_version: u32, user: &str, password: &str, db: &str) -> Vec<u8> {
    let mut fixed = vec![0u8; 94];
    fixed[4..8].copy_from_slice(&tds_version.to_le_bytes());
    fixed[8..12].copy_from_slice(&4096u32.to_le_bytes());

    let mut var = Vec::new();
    let mut put_str = |off_pos: usize, len_pos: usize, s: &str| {
        let u16s: Vec<u16> = s.encode_utf16().collect();
        let off = (94 + var.len()) as u16;
        let len = u16s.len() as u16;
        fixed[off_pos..off_pos + 2].copy_from_slice(&off.to_le_bytes());
        fixed[len_pos..len_pos + 2].copy_from_slice(&len.to_le_bytes());
        for u in u16s {
            var.extend_from_slice(&u.to_le_bytes());
        }
    };

    put_str(40, 42, user);
    put_str(68, 70, db);
    drop(put_str);
    // Password
    let pw_bytes = encode_tds_password(password);
    let pw_off = (94 + var.len()) as u16;
    let pw_chars = (pw_bytes.len() / 2) as u16;
    fixed[44..46].copy_from_slice(&pw_off.to_le_bytes());
    fixed[46..48].copy_from_slice(&pw_chars.to_le_bytes());
    var.extend_from_slice(&pw_bytes);

    let total = (fixed.len() + var.len()) as u32;
    fixed[0..4].copy_from_slice(&total.to_le_bytes());
    fixed.extend_from_slice(&var);
    fixed
}

fn find_loginack_tds_version(tokens_buf: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i < tokens_buf.len() {
        let tok = tokens_buf[i];
        i += 1;
        match tok {
            0xAD => {
                // LOGINACK: u16 len, u8 interface, u32 BE tds_version
                if i + 7 > tokens_buf.len() {
                    return None;
                }
                return Some(u32::from_be_bytes([
                    tokens_buf[i + 3],
                    tokens_buf[i + 4],
                    tokens_buf[i + 5],
                    tokens_buf[i + 6],
                ]));
            }
            0xE3 | 0xAB | 0xAA => {
                if i + 2 > tokens_buf.len() {
                    return None;
                }
                let len = u16::from_le_bytes([tokens_buf[i], tokens_buf[i + 1]]) as usize;
                i += 2 + len;
            }
            0xFD => {
                i += 12;
            }
            _ => return None,
        }
    }
    None
}

#[tokio::test]
async fn test_odbc_catalog_rpcs_over_wire_and_loginack_tds_version() {
    use tsql_lite_server::tds::packet::{self, RPC, TDS7_LOGIN, TDS7_PRELOGIN};
    use tsql_lite_server::tds::prelogin::{build_prelogin_response, ENCRYPT_OFF};
    use tsql_lite_server::tds::tokens::{COLMETADATA_TOKEN, ERROR_TOKEN, ROW_TOKEN};

    let port = start_server().await;

    // Seed a table with PK and a stored procedure via tiberius.
    let mut client = connect(port).await;
    client
        .execute(
            "CREATE TABLE dbo.RpcCatItems (Id INT PRIMARY KEY, Title NVARCHAR(50))",
            &[],
        )
        .await
        .unwrap();
    client
        .execute(
            "CREATE PROCEDURE dbo.usp_RpcCatHello @Name NVARCHAR(50) AS SELECT @Name",
            &[],
        )
        .await
        .unwrap();
    client
        .execute("CREATE VIEW dbo.vRpcCatItems AS SELECT Id, Title FROM dbo.RpcCatItems", &[])
        .await
        .unwrap();
    drop(client);

    // Raw TDS handshake to verify LOGINACK echoes supported client TDS 7.x versions.
    for client_ver in [0x7209_0002u32, 0x730B_0003u32, 0x7400_0004u32] {
        let mut vtcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        vtcp.set_nodelay(true).unwrap();
        let prelogin = build_prelogin_response(ENCRYPT_OFF);
        packet::write_packet(&mut vtcp, TDS7_PRELOGIN, &prelogin)
            .await
            .unwrap();
        let _ = packet::read_message(&mut vtcp).await.unwrap();
        let login = build_login7_packet(client_ver, "sa", "", "master");
        packet::write_packet(&mut vtcp, TDS7_LOGIN, &login)
            .await
            .unwrap();
        let (_, login_resp) = packet::read_message(&mut vtcp).await.unwrap();
        assert_eq!(
            find_loginack_tds_version(&login_resp),
            Some(client_ver),
            "LOGINACK should echo client TDS version 0x{client_ver:08X}"
        );
    }

    // Raw TDS 7.3 session for catalog RPC wire checks.
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tcp.set_nodelay(true).unwrap();

    let prelogin = build_prelogin_response(ENCRYPT_OFF);
    packet::write_packet(&mut tcp, TDS7_PRELOGIN, &prelogin)
        .await
        .unwrap();
    let _ = packet::read_message(&mut tcp).await.unwrap();

    let login = build_login7_packet(0x730B_0003, "sa", "", "master");
    packet::write_packet(&mut tcp, TDS7_LOGIN, &login)
        .await
        .unwrap();
    let (_, login_resp) = packet::read_message(&mut tcp).await.unwrap();
    assert_eq!(
        find_loginack_tds_version(&login_resp),
        Some(0x730B_0003),
        "LOGINACK should negotiate down to client TDS 7.3 version"
    );

    // Exercise the exact catalog RPCs ODBC Driver 17/18 send on GetSchema(),
    // plus named out-of-order parameters, sp_sproc_columns, and quote escaping.
    for (proc_name, params, expected_marker) in [
        (
            "[sys].sp_tables",
            vec![("", None), ("", Some("%"))],
            Some("RpcCatItems"),
        ),
        (
            "[sys].sp_tables",
            vec![
                ("@table_owner", Some("dbo")),
                ("@table_name", Some("RpcCatItems")),
            ],
            Some("RpcCatItems"),
        ),
        (
            "[sys].sp_tables",
            vec![("", Some("O'Brien")), ("", Some("dbo"))],
            None,
        ),
        (
            "[sys].sp_columns_100",
            vec![("", None), ("", Some("%")), ("", None), ("", None)],
            Some("Title"),
        ),
        (
            "[sys].sp_stored_procedures",
            vec![("", None), ("", Some("%"))],
            Some("usp_RpcCatHello"),
        ),
        (
            "[sys].sp_sproc_columns",
            vec![("", Some("usp_RpcCatHello")), ("", Some("dbo"))],
            Some("@Name"),
        ),
        (
            "[sys].sp_pkeys",
            vec![("", Some("RpcCatItems")), ("", Some("dbo"))],
            Some("Id"),
        ),
        (
            "[sys].sp_tables",
            vec![("", None), ("", Some("%")), ("", None), ("", Some("VIEW"))],
            Some("vRpcCatItems"),
        ),
        ("[sys].sp_datatype_info_100", vec![], Some("int")),
    ] {
        let pkt = build_rpc_catalog_packet(proc_name, &params);
        packet::write_packet(&mut tcp, RPC, &pkt).await.unwrap();
        let (_, resp) = packet::read_message(&mut tcp).await.unwrap();
        assert!(
            !resp.contains(&ERROR_TOKEN),
            "{proc_name} returned ERROR token: {resp:02X?}"
        );
        if let Some(expected_marker) = expected_marker {
            assert!(
                resp.contains(&COLMETADATA_TOKEN) && resp.contains(&ROW_TOKEN),
                "{proc_name} should return COLMETADATA and at least one ROW"
            );
            let marker_utf16: Vec<u8> = expected_marker
                .encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            let marker_ascii = expected_marker.as_bytes();
            assert!(
                resp.windows(marker_utf16.len())
                    .any(|w| w == marker_utf16.as_slice())
                    || resp.windows(marker_ascii.len()).any(|w| w == marker_ascii),
                "{proc_name} response missing expected marker '{expected_marker}'"
            );
        }
    }

    // Verify sp_datatype_info_100 @data_type = 4 (SQL_INTEGER) filters to int / int identity only.
    let mut filter_pkt = Vec::new();
    filter_pkt.extend_from_slice(&4u32.to_le_bytes());
    let name_u16: Vec<u16> = "[sys].sp_datatype_info_100".encode_utf16().collect();
    filter_pkt.extend_from_slice(&(name_u16.len() as u16).to_le_bytes());
    for u in name_u16 {
        filter_pkt.extend_from_slice(&u.to_le_bytes());
    }
    filter_pkt.extend_from_slice(&0u16.to_le_bytes()); // OptionFlags
    let pn: Vec<u16> = "@data_type".encode_utf16().collect();
    filter_pkt.push(pn.len() as u8);
    for u in pn {
        filter_pkt.extend_from_slice(&u.to_le_bytes());
    }
    filter_pkt.push(0x00); // status flags
    filter_pkt.push(0x26); // INTNTYPE
    filter_pkt.push(0x04); // max_len = 4
    filter_pkt.push(0x04); // actual_len = 4
    filter_pkt.extend_from_slice(&4i32.to_le_bytes()); // SQL_INTEGER
    packet::write_packet(&mut tcp, RPC, &filter_pkt).await.unwrap();
    let (_, filtered_resp) = packet::read_message(&mut tcp).await.unwrap();
    assert!(!filtered_resp.contains(&ERROR_TOKEN));
    assert!(filtered_resp.windows(12).any(|w| w == b"int identity"));
    assert!(!filtered_resp.windows(7).any(|w| w == b"varchar"));

    // Verify sp_columns_100 emits all 29 SQL Server 2019 columns (including SS_DATA_TYPE)
    // and returns real metadata rows for RpcCatItems.
    let cols_pkt = build_rpc_catalog_packet(
        "[sys].sp_columns_100",
        &[("", Some("RpcCatItems")), ("", Some("dbo"))],
    );
    packet::write_packet(&mut tcp, RPC, &cols_pkt).await.unwrap();
    let (_, cols_resp) = packet::read_message(&mut tcp).await.unwrap();
    assert!(!cols_resp.contains(&ERROR_TOKEN));
    assert_eq!(cols_resp[0], COLMETADATA_TOKEN);
    assert_eq!(u16::from_le_bytes([cols_resp[1], cols_resp[2]]), 29);
    let ss_dt_u16: Vec<u8> = "SS_DATA_TYPE"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    assert!(cols_resp
        .windows(ss_dt_u16.len())
        .any(|w| w == ss_dt_u16.as_slice()));
    let title_u16: Vec<u8> = "Title".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    assert!(cols_resp
        .windows(title_u16.len())
        .any(|w| w == title_u16.as_slice()));

    // Verify sp_columns_100 also returns full 29-column metadata for views (vRpcCatItems).
    let view_cols_pkt = build_rpc_catalog_packet(
        "[sys].sp_columns_100",
        &[("", Some("vRpcCatItems")), ("", Some("dbo"))],
    );
    packet::write_packet(&mut tcp, RPC, &view_cols_pkt)
        .await
        .unwrap();
    let (_, view_cols_resp) = packet::read_message(&mut tcp).await.unwrap();
    assert!(!view_cols_resp.contains(&ERROR_TOKEN));
    assert_eq!(view_cols_resp[0], COLMETADATA_TOKEN);
    assert_eq!(u16::from_le_bytes([view_cols_resp[1], view_cols_resp[2]]), 29);
    assert!(
        view_cols_resp.contains(&ROW_TOKEN),
        "sp_columns_100 must return metadata rows for views"
    );
    assert!(view_cols_resp
        .windows(title_u16.len())
        .any(|w| w == title_u16.as_slice()));

    // Verify new ODBC/JDBC catalog RPCs (sp_fkeys, sp_statistics_100, sp_table_privileges,
    // sp_column_privileges, sp_sproc_columns_100) over raw TDS RPC.
    for (proc_name, params, expected_marker) in [
        (
            "[sys].sp_statistics_100",
            vec![("", Some("RpcCatItems")), ("", Some("dbo"))],
            "RpcCatItems",
        ),
        (
            "[sys].sp_table_privileges",
            vec![("", Some("RpcCatItems")), ("", Some("dbo"))],
            "SELECT",
        ),
        (
            "[sys].sp_column_privileges",
            vec![("", Some("RpcCatItems")), ("", Some("dbo")), ("", None), ("", Some("Title"))],
            "Title",
        ),
        (
            "[sys].sp_sproc_columns_100",
            vec![("", Some("usp_RpcCatHello")), ("", Some("dbo"))],
            "@Name",
        ),
    ] {
        let pkt = build_rpc_catalog_packet(proc_name, &params);
        packet::write_packet(&mut tcp, RPC, &pkt).await.unwrap();
        let (_, resp) = packet::read_message(&mut tcp).await.unwrap();
        assert!(
            !resp.contains(&ERROR_TOKEN),
            "{proc_name} returned ERROR token"
        );
        assert!(
            resp.contains(&COLMETADATA_TOKEN) && resp.contains(&ROW_TOKEN),
            "{proc_name} should return COLMETADATA and ROW"
        );
        let marker_u16: Vec<u8> = expected_marker
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let marker_ascii = expected_marker.as_bytes();
        assert!(
            resp.windows(marker_u16.len()).any(|w| w == marker_u16.as_slice())
                || resp.windows(marker_ascii.len()).any(|w| w == marker_ascii),
            "{proc_name} missing marker '{expected_marker}'"
        );
    }

    // Seed a child FK table and verify sp_fkeys returns the FK relationship.
    let mut fk_seed = connect(port).await;
    fk_seed
        .execute(
            "CREATE TABLE dbo.RpcCatChild (ChildId INT PRIMARY KEY, ItemId INT NOT NULL CONSTRAINT FK_RpcCatChild_Item FOREIGN KEY REFERENCES dbo.RpcCatItems(Id))",
            &[],
        )
        .await
        .unwrap();
    drop(fk_seed);
    let fk_pkt = build_rpc_catalog_packet(
        "[sys].sp_fkeys",
        &[("", Some("RpcCatItems")), ("", Some("dbo"))],
    );
    packet::write_packet(&mut tcp, RPC, &fk_pkt).await.unwrap();
    let (_, fk_resp) = packet::read_message(&mut tcp).await.unwrap();
    assert!(!fk_resp.contains(&ERROR_TOKEN));
    let fk_u16: Vec<u8> = "FK_RpcCatChild_Item"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    assert!(fk_resp.windows(fk_u16.len()).any(|w| w == fk_u16.as_slice()));
}
