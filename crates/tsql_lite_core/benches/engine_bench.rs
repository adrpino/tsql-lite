use divan::black_box;
use tsql_lite_core::{parse_batch, Database, SessionId, SessionManager, StatementExecutor};

fn main() {
    divan::main();
}

fn new_db_and_session() -> (Database, SessionId) {
    let db = Database::new();
    let sid = db.create_session();
    (db, sid)
}

fn exec_sql(db: &Database, sid: SessionId, sql: &str) {
    let stmts = parse_batch(sql).expect("parse batch");
    db.executor()
        .execute_session_batch(sid, stmts)
        .expect("exec batch");
}

fn query_rows(db: &Database, sid: SessionId, sql: &str) -> usize {
    let stmts = parse_batch(sql).expect("parse query");
    db.executor()
        .execute_session_batch(sid, stmts)
        .expect("exec query")
        .map_or(0, |r| r.rows.len())
}

fn seed_orders_db(customers: usize, orders: usize) -> (Database, SessionId) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.Customers (
            Id INT PRIMARY KEY,
            Region NVARCHAR(20) NOT NULL,
            Name NVARCHAR(100) NOT NULL
        );
        CREATE TABLE dbo.Orders (
            Id INT PRIMARY KEY,
            CustomerId INT NOT NULL,
            Amount DECIMAL(12, 2) NOT NULL,
            Status NVARCHAR(20) NOT NULL
        );",
    );

    let mut sql = String::with_capacity(customers * 56 + orders * 64);
    for c in 1..=customers {
        let region = match c % 4 {
            0 => "NORTH",
            1 => "SOUTH",
            2 => "EAST",
            _ => "WEST",
        };
        sql.push_str(&format!(
            "INSERT INTO dbo.Customers (Id, Region, Name) VALUES ({c}, N'{region}', N'Customer_{c}');\n"
        ));
    }
    for o in 1..=orders {
        let cid = (o % customers) + 1;
        let amount = (o % 250) + 10;
        let status = if o % 5 == 0 { "CANCELLED" } else { "PAID" };
        sql.push_str(&format!(
            "INSERT INTO dbo.Orders (Id, CustomerId, Amount, Status) VALUES ({o}, {cid}, {amount}.50, N'{status}');\n"
        ));
    }
    exec_sql(&db, sid, &sql);
    (db, sid)
}

#[divan::bench]
fn bench_01_cold_db_new_and_select_1() {
    let (db, sid) = new_db_and_session();
    black_box(query_rows(&db, sid, "SELECT 1 AS n;"));
}

#[divan::bench]
fn bench_02_parse_complex_procedure() {
    let sql = "
        CREATE PROCEDURE dbo.usp_OrderSummary
            @Region NVARCHAR(20),
            @MinAmount DECIMAL(12, 2) = 0
        AS
        BEGIN
            SET NOCOUNT ON;
            WITH ActiveOrders AS (
                SELECT o.Id, o.CustomerId, o.Amount,
                       ROW_NUMBER() OVER (PARTITION BY o.CustomerId ORDER BY o.Amount DESC) AS rn
                FROM dbo.Orders o
                WHERE o.Status = N'PAID' AND o.Amount >= @MinAmount
            )
            SELECT c.Region, c.Name, COUNT(*) AS OrderCount, SUM(a.Amount) AS TotalAmount
            FROM dbo.Customers c
            INNER JOIN ActiveOrders a ON a.CustomerId = c.Id
            WHERE c.Region = @Region AND a.rn <= 5
            GROUP BY c.Region, c.Name
            ORDER BY TotalAmount DESC, c.Name ASC;
        END;
    ";
    let stmts = parse_batch(black_box(sql)).expect("parse");
    black_box(stmts.len());
}

#[divan::bench]
fn bench_03_insert_500_rows(bencher: divan::Bencher) {
    let mut insert_sql = String::with_capacity(500 * 64);
    for i in 1..=500 {
        insert_sql.push_str(&format!(
            "INSERT INTO dbo.Items (Id, Code, Price) VALUES ({i}, N'ITEM_{i}', {i}.25);\n"
        ));
    }
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            exec_sql(
                &db,
                sid,
                "CREATE TABLE dbo.Items (Id INT PRIMARY KEY, Code NVARCHAR(32), Price DECIMAL(10, 2));",
            );
            (db, sid)
        })
        .bench_local_values(|(db, sid)| {
            exec_sql(&db, sid, black_box(&insert_sql));
            black_box(db);
        });
}

#[divan::bench]
fn bench_04_pk_point_lookup(bencher: divan::Bencher) {
    let (db, sid) = seed_orders_db(200, 1000);
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT Id, CustomerId, Amount, Status FROM dbo.Orders WHERE Id = 777;",
        ))
    });
}

#[divan::bench]
fn bench_05_join_group_by_order_by(bencher: divan::Bencher) {
    let (db, sid) = seed_orders_db(200, 1000);
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT c.Region, COUNT(*) AS OrderCount, SUM(o.Amount) AS TotalAmount
             FROM dbo.Orders o
             INNER JOIN dbo.Customers c ON c.Id = o.CustomerId
             WHERE o.Status = N'PAID'
             GROUP BY c.Region
             ORDER BY TotalAmount DESC;",
        ))
    });
}

#[divan::bench]
fn bench_06_hash_in_subquery(bencher: divan::Bencher) {
    let (db, sid) = seed_orders_db(200, 1000);
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT COUNT(*) AS Cnt
             FROM dbo.Orders
             WHERE CustomerId IN (SELECT Id FROM dbo.Customers WHERE Region IN (N'NORTH', N'EAST'));",
        ))
    });
}

#[divan::bench]
fn bench_07_procedural_while_loop(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "DECLARE @i INT = 0, @acc BIGINT = 0;
             WHILE @i < 200
             BEGIN
                 SET @i = @i + 1;
                 SET @acc = @acc + (@i * 3 - 1);
             END
             SELECT @acc AS Total;",
        ))
    });
}

#[divan::bench]
fn bench_08_for_json_path(bencher: divan::Bencher) {
    let (db, sid) = seed_orders_db(50, 200);
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT TOP 50 o.Id, o.CustomerId, o.Amount, o.Status
             FROM dbo.Orders o
             ORDER BY o.Id
             FOR JSON PATH;",
        ))
    });
}

#[divan::bench]
fn bench_09_read_committed_select_in_tx(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    let mut ddl = String::new();
    for i in 0..200 {
        ddl.push_str(&format!(
            "CREATE TABLE dbo.CatalogTable_{i} (Id INT PRIMARY KEY, Val INT);\n"
        ));
    }
    ddl.push_str("INSERT INTO dbo.CatalogTable_0 VALUES (1, 42);");
    exec_sql(&db, sid, &ddl);
    exec_sql(&db, sid, "BEGIN TRANSACTION;");
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT Val FROM dbo.CatalogTable_0 WHERE Id = 1;",
        ))
    });
    exec_sql(&db, sid, "ROLLBACK TRANSACTION;");
}

#[divan::bench]
fn bench_10_top_row_number_const_order_cross_join(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(&db, sid, "CREATE TABLE dbo.NumSource (Id INT NOT NULL);");
    let mut i = 1usize;
    while i <= 1_000 {
        let end = (i + 499).min(1_000);
        let vals: Vec<String> = (i..=end).map(|k| format!("({k})")).collect();
        exec_sql(
            &db,
            sid,
            &format!("INSERT INTO dbo.NumSource (Id) VALUES {};", vals.join(",")),
        );
        i = end + 1;
    }
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT TOP (1500)
                 DATEADD(
                     MINUTE,
                     CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT),
                     '2026-01-01T00:00:00'
                 )
             FROM dbo.NumSource A
             CROSS JOIN dbo.NumSource B;",
        ))
    });
}

#[divan::bench]
fn bench_11_window_row_number_const_order_2000_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(&db, sid, "CREATE TABLE dbo.NumSource (Id INT NOT NULL);");
    let mut i = 1usize;
    while i <= 2_000 {
        let end = (i + 499).min(2_000);
        let vals: Vec<String> = (i..=end).map(|k| format!("({k})")).collect();
        exec_sql(
            &db,
            sid,
            &format!("INSERT INTO dbo.NumSource (Id) VALUES {};", vals.join(",")),
        );
        i = end + 1;
    }
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn FROM dbo.NumSource;",
        ))
    });
}

fn seed_temp_unique_rows(db: &Database, sid: SessionId, row_count: usize) {
    exec_sql(
        db,
        sid,
        "CREATE TABLE dbo.EventBatch (
            GroupId INT NOT NULL,
            EventTime DATETIME2(0) NOT NULL,
            PublishedTime DATETIME2(0) NOT NULL,
            Amount DECIMAL(12, 4) NOT NULL
        );",
    );
    let mut i = 1usize;
    while i <= row_count {
        let end = (i + 499).min(row_count);
        let vals: Vec<String> = (i..=end)
            .map(|k| {
                let day = ((k - 1) / 60) + 1;
                let min = (k - 1) % 60;
                format!(
                    "(1, '2026-01-{day:02}T00:{min:02}:00', '2026-01-{day:02}T00:{min:02}:00', {k}.2500)"
                )
            })
            .collect();
        exec_sql(
            db,
            sid,
            &format!(
                "INSERT INTO dbo.EventBatch (GroupId, EventTime, PublishedTime, Amount) VALUES {};",
                vals.join(",")
            ),
        );
        i = end + 1;
    }
}

#[divan::bench]
fn bench_12_create_unique_index_1500_rows(bencher: divan::Bencher) {
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            seed_temp_unique_rows(&db, sid, 1_500);
            (db, sid)
        })
        .bench_local_values(|(db, sid)| {
            exec_sql(
                &db,
                sid,
                "CREATE UNIQUE CLUSTERED INDEX CX ON dbo.EventBatch (GroupId, EventTime, PublishedTime);",
            );
            black_box(db);
        });
}

#[divan::bench]
fn bench_13_insert_1500_rows_with_unique_index(bencher: divan::Bencher) {
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            seed_temp_unique_rows(&db, sid, 1_500);
            exec_sql(
                &db,
                sid,
                "CREATE TABLE dbo.EventBatchCopy (
                    GroupId INT NOT NULL,
                    EventTime DATETIME2(0) NOT NULL,
                    PublishedTime DATETIME2(0) NOT NULL,
                    Amount DECIMAL(12, 4) NOT NULL
                );
                CREATE UNIQUE CLUSTERED INDEX CX ON dbo.EventBatchCopy (GroupId, EventTime, PublishedTime);",
            );
            (db, sid)
        })
        .bench_local_values(|(db, sid)| {
            exec_sql(
                &db,
                sid,
                "INSERT INTO dbo.EventBatchCopy (GroupId, EventTime, PublishedTime, Amount)
                 SELECT GroupId, EventTime, PublishedTime, Amount FROM dbo.EventBatch;",
            );
            black_box(db);
        });
}

#[divan::bench]
fn bench_14_update_1500_rows_with_incoming_fk_catalog(bencher: divan::Bencher) {
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            let mut ddl = String::from(
                "CREATE TABLE dbo.ParentEvents (
                    Id INT NOT NULL PRIMARY KEY,
                    IsActive BIT NOT NULL
                );
                CREATE TABLE dbo.ChildRefs (
                    Id INT NOT NULL PRIMARY KEY,
                    ParentId INT NOT NULL REFERENCES dbo.ParentEvents(Id)
                );",
            );
            for i in 0..200 {
                ddl.push_str(&format!(
                    "CREATE TABLE dbo.AuxCatalog_{i} (Id INT PRIMARY KEY, Val INT);\n"
                ));
            }
            exec_sql(&db, sid, &ddl);
            let mut i = 1usize;
            while i <= 1_500 {
                let end = (i + 499).min(1_500);
                let vals: Vec<String> = (i..=end).map(|k| format!("({k}, 0)")).collect();
                exec_sql(
                    &db,
                    sid,
                    &format!(
                        "INSERT INTO dbo.ParentEvents (Id, IsActive) VALUES {};",
                        vals.join(",")
                    ),
                );
                i = end + 1;
            }
            (db, sid)
        })
        .bench_local_values(|(db, sid)| {
            exec_sql(&db, sid, "UPDATE dbo.ParentEvents SET IsActive = 1;");
            black_box(db);
        });
}

fn seed_wide_catalog_db(table_count: usize, cols_per_table: usize) -> (Database, SessionId) {
    let (db, sid) = new_db_and_session();
    for t in 0..table_count {
        let mut cols = Vec::with_capacity(cols_per_table);
        cols.push("Id INT PRIMARY KEY".to_string());
        for c in 1..cols_per_table {
            cols.push(format!("Col_{c} INT NOT NULL DEFAULT 0"));
        }
        exec_sql(
            &db,
            sid,
            &format!("CREATE TABLE dbo.CatTbl_{t} ({});", cols.join(", ")),
        );
    }
    for v in 0..50 {
        exec_sql(
            &db,
            sid,
            &format!(
                "CREATE VIEW dbo.CatView_{v} AS SELECT Id FROM dbo.CatTbl_{};",
                v % table_count
            ),
        );
    }
    for p in 0..50 {
        exec_sql(
            &db,
            sid,
            &format!("CREATE PROCEDURE dbo.usp_CatProc_{p} AS BEGIN SELECT 1 AS Ok; END;"),
        );
    }
    (db, sid)
}

#[divan::bench]
fn bench_15_not_exists_join_sys_objects(bencher: divan::Bencher) {
    let (db, sid) = seed_wide_catalog_db(200, 10);
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.ObjectSnapshot (
            SchemaName SYSNAME NOT NULL,
            ObjectName SYSNAME NOT NULL
        );
        INSERT INTO dbo.ObjectSnapshot (SchemaName, ObjectName)
        SELECT s.name, o.name
        FROM sys.schemas s, sys.objects o
        WHERE s.schema_id = o.schema_id;
        INSERT INTO dbo.ObjectSnapshot (SchemaName, ObjectName)
        VALUES (N'dbo', N'usp_ObsoleteMissing_1'), (N'dbo', N'usp_ObsoleteMissing_2');",
    );
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT COUNT(*) AS LiveCount
             FROM dbo.ObjectSnapshot snap
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM sys.schemas s, sys.objects o
                 WHERE s.schema_id = o.schema_id
                   AND s.name = snap.SchemaName
                   AND o.name = snap.ObjectName
             );",
        ));
        black_box(query_rows(
            &db,
            sid,
            "SELECT c.ObjectSchemaName, c.ObjectName, p.ObjectName AS ParentName
             FROM (
                 SELECT o.object_id, o.parent_object_id, s.name AS ObjectSchemaName, o.name AS ObjectName
                 FROM sys.schemas s, sys.objects o
                 WHERE s.schema_id = o.schema_id
             ) c
             LEFT OUTER JOIN (
                 SELECT o.object_id, s.name AS ObjectSchemaName, o.name AS ObjectName
                 FROM sys.schemas s, sys.objects o
                 WHERE s.schema_id = o.schema_id
             ) p ON p.object_id = c.parent_object_id;",
        ));
    });
}

#[divan::bench]
fn bench_16_sys_all_columns_cross_join_top_1500(bencher: divan::Bencher) {
    let (db, sid) = seed_wide_catalog_db(200, 10);
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT TOP (1500)
                 DATEADD(
                     MINUTE,
                     CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT),
                     '2026-01-01T00:00:00'
                 )
             FROM sys.all_columns A
             CROSS JOIN sys.all_columns B;",
        ));
    });
}

#[divan::bench]
fn bench_17_insert_900_single_rows_into_pk_table(bencher: divan::Bencher) {
    bencher
        .with_inputs(new_db_and_session)
        .bench_local_values(|(db, sid)| {
            exec_sql(
                &db,
                sid,
                "DECLARE @tbl TABLE (listpos INT IDENTITY(1, 1) NOT NULL, number INT NOT NULL PRIMARY KEY);
                 DECLARE @i INT = 1;
                 WHILE @i <= 900
                 BEGIN
                     INSERT INTO @tbl (number) VALUES (@i);
                     SET @i = @i + 1;
                 END
                 SELECT COUNT(*) FROM @tbl;",
            );
            black_box(db);
        });
}

#[divan::bench]
fn bench_17b_insert_900_single_rows_no_pk(bencher: divan::Bencher) {
    bencher
        .with_inputs(new_db_and_session)
        .bench_local_values(|(db, sid)| {
            exec_sql(
                &db,
                sid,
                "DECLARE @tbl TABLE (listpos INT IDENTITY(1, 1) NOT NULL, number INT NOT NULL);
                 DECLARE @i INT = 1;
                 WHILE @i <= 900
                 BEGIN
                     INSERT INTO @tbl (number) VALUES (@i);
                     SET @i = @i + 1;
                 END
                 SELECT COUNT(*) FROM @tbl;",
            );
            black_box(db);
        });
}

#[divan::bench]
fn bench_17c_insert_2500_single_rows_into_pk_table(bencher: divan::Bencher) {
    bencher
        .with_inputs(new_db_and_session)
        .bench_local_values(|(db, sid)| {
            exec_sql(
                &db,
                sid,
                "DECLARE @tbl TABLE (listpos INT IDENTITY(1, 1) NOT NULL, number INT NOT NULL PRIMARY KEY);
                 DECLARE @i INT = 1;
                 WHILE @i <= 2500
                 BEGIN
                     INSERT INTO @tbl (number) VALUES (@i);
                     SET @i = @i + 1;
                 END
                 SELECT COUNT(*) FROM @tbl;",
            );
            black_box(db);
        });
}
