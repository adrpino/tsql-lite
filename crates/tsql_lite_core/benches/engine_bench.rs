use divan::black_box;
use tsql_lite_core::storage::btree_index::{BTreeIndex, IndexKey};
use tsql_lite_core::types::Value;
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

fn seed_int_rows_sql(table: &str, count: usize, start: usize) -> String {
    format!(
        "WITH N(n) AS (
             SELECT 1
             UNION ALL
             SELECT n + 1 FROM N WHERE n < {count}
         )
         INSERT INTO {table} (Id, Val)
         SELECT n + {offset}, (n * 17) % {count}
         FROM N
         OPTION (MAXRECURSION 0);",
        offset = start.saturating_sub(1)
    )
}

#[divan::bench]
fn bench_18_delete_1_row_from_indexed_table(bencher: divan::Bencher) {
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            exec_sql(
                &db,
                sid,
                "CREATE TABLE dbo.DelT (Id INT PRIMARY KEY, Val INT NOT NULL, Payload NVARCHAR(64) NOT NULL DEFAULT N'sample_payload_data');
                 CREATE INDEX IX_DelT_Val ON dbo.DelT (Val);",
            );
            exec_sql(
                &db,
                sid,
                "WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 5000)
                 INSERT INTO dbo.DelT (Id, Val) SELECT n, n * 3 FROM N OPTION (MAXRECURSION 0);",
            );
            (db, sid)
        })
        .bench_local_values(|(db, sid)| {
            exec_sql(&db, sid, "DELETE FROM dbo.DelT WHERE Id = 2500;");
            black_box(db);
        });
}

#[divan::bench]
fn bench_19_offset_10_fetch_5_from_5000_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.PageT (Id INT NOT NULL, Val INT NOT NULL);",
    );
    exec_sql(&db, sid, &seed_int_rows_sql("dbo.PageT", 5000, 1));
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT Id, Val FROM dbo.PageT ORDER BY Id OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY;",
        ));
    });
}

#[divan::bench]
fn bench_20_distinct_aggregates_2500_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.AggT (Id INT NOT NULL, Val INT NOT NULL);",
    );
    exec_sql(&db, sid, &seed_int_rows_sql("dbo.AggT", 2500, 1));
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT COUNT(DISTINCT Val), SUM(DISTINCT Val), AVG(DISTINCT Val) FROM dbo.AggT;",
        ));
    });
}

#[divan::bench]
fn bench_21_update_1500_child_rows_non_fk_col(bencher: divan::Bencher) {
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            exec_sql(
                &db,
                sid,
                "CREATE TABLE dbo.FkParent (Id INT PRIMARY KEY, Name NVARCHAR(32) NOT NULL);
                 CREATE TABLE dbo.FkChild (
                     Id INT PRIMARY KEY,
                     ParentId INT NOT NULL,
                     Note NVARCHAR(32) NOT NULL,
                     CONSTRAINT FK_FkChild_FkParent FOREIGN KEY (ParentId) REFERENCES dbo.FkParent(Id)
                 );",
            );
            exec_sql(
                &db,
                sid,
                "WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 2000)
                 INSERT INTO dbo.FkParent (Id, Name) SELECT n, N'p' FROM N OPTION (MAXRECURSION 0);
                 WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1500)
                 INSERT INTO dbo.FkChild (Id, ParentId, Note) SELECT n, n, N'old' FROM N OPTION (MAXRECURSION 0);",
            );
            (db, sid)
        })
        .bench_local_values(|(db, sid)| {
            exec_sql(&db, sid, "UPDATE dbo.FkChild SET Note = N'new';");
            black_box(db);
        });
}

#[divan::bench]
fn bench_22_merge_500_into_500_with_not_matched_by_source(bencher: divan::Bencher) {
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            exec_sql(
                &db,
                sid,
                "CREATE TABLE dbo.MergeTarget (Id INT PRIMARY KEY, Val INT NOT NULL);
                 CREATE TABLE dbo.MergeSource (Id INT PRIMARY KEY, Val INT NOT NULL);",
            );
            exec_sql(&db, sid, &seed_int_rows_sql("dbo.MergeTarget", 500, 1));
            exec_sql(&db, sid, &seed_int_rows_sql("dbo.MergeSource", 500, 251));
            (db, sid)
        })
        .bench_local_values(|(db, sid)| {
            exec_sql(
                &db,
                sid,
                "MERGE INTO dbo.MergeTarget AS t
                 USING dbo.MergeSource AS s
                 ON t.Id = s.Id
                 WHEN MATCHED THEN UPDATE SET t.Val = s.Val
                 WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (s.Id, s.Val)
                 WHEN NOT MATCHED BY SOURCE THEN DELETE;",
            );
            black_box(db);
        });
}

#[divan::bench]
fn bench_23_window_with_scalar_subquery_500_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.WinSubT (Id INT NOT NULL, Val INT NOT NULL);",
    );
    exec_sql(&db, sid, &seed_int_rows_sql("dbo.WinSubT", 500, 1));
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT Id, ROW_NUMBER() OVER (ORDER BY Id) AS rn, (SELECT 1) AS c FROM dbo.WinSubT;",
        ));
    });
}

#[divan::bench]
fn bench_24_query_cte_view_over_3000_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.ViewBase (Id INT NOT NULL, Val INT NOT NULL);
         CREATE VIEW dbo.v_CteBase AS
         WITH c AS (SELECT Id, Val FROM dbo.ViewBase WHERE Val > 500)
         SELECT Id, Val FROM c;",
    );
    exec_sql(&db, sid, &seed_int_rows_sql("dbo.ViewBase", 3000, 1));
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, "SELECT Id, Val FROM dbo.v_CteBase;"));
    });
}

#[divan::bench]
fn bench_25_btree_seek_range_10000_entries(bencher: divan::Bencher) {
    let mut idx = BTreeIndex::new(vec![0], true, true);
    for i in 0..10_000i32 {
        idx.insert_key(i as usize, IndexKey::new(vec![Value::Int(i)]))
            .expect("insert key");
    }
    let lo = Value::Int(5000);
    let hi = Value::Int(5010);
    bencher.bench_local(|| {
        black_box(idx.seek_range(Some(&lo), Some(&hi)));
    });
}

#[divan::bench]
fn bench_26_parse_nested_trim_depth_16(bencher: divan::Bencher) {
    let mut expr = "'  hello  '".to_string();
    for _ in 0..16 {
        expr = format!("TRIM({expr})");
    }
    let sql = format!("SELECT {expr};");
    bencher.bench_local(|| {
        black_box(parse_batch(&sql).expect("parse nested TRIM"));
    });
}

#[divan::bench]
fn bench_27_object_id_sys_columns_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_wide_catalog_db(100, 10);
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.ObjProbe (Id INT NOT NULL, Val INT NOT NULL);",
    );
    exec_sql(&db, sid, &seed_int_rows_sql("dbo.ObjProbe", 500, 1));
    bencher.bench_local(|| {
        black_box(query_rows(
            &db,
            sid,
            "SELECT OBJECT_ID('sys.columns') FROM dbo.ObjProbe;",
        ));
    });
}

fn seed_predicate_bench_db(row_count: usize) -> (Database, SessionId) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.PredT (
            Id INT NOT NULL,
            Tag VARCHAR(32) NOT NULL,
            Lo INT NULL,
            Hi INT NULL
        );",
    );
    let mut i = 0usize;
    while i < row_count {
        let end = (i + 499).min(row_count - 1);
        let vals: Vec<String> = (i..=end)
            .map(|k| {
                let lo = if k % 10 == 0 {
                    "NULL".to_string()
                } else {
                    (k % 100).to_string()
                };
                let hi = if k % 13 == 0 {
                    "NULL".to_string()
                } else {
                    ((k % 100) + 50).to_string()
                };
                format!("({k}, 'category_label_{:02}', {lo}, {hi})", k % 25)
            })
            .collect();
        exec_sql(
            &db,
            sid,
            &format!(
                "INSERT INTO dbo.PredT (Id, Tag, Lo, Hi) VALUES {};",
                vals.join(",")
            ),
        );
        i = end + 1;
    }
    (db, sid)
}

#[divan::bench]
fn bench_28_in_list_varchar_2000_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_predicate_bench_db(2_000);
    let sql = "SELECT Id FROM dbo.PredT
               WHERE Tag IN (
                   'category_label_01','category_label_02','category_label_03',
                   'category_label_04','category_label_05','category_label_06',
                   'category_label_07','category_label_08','category_label_09',
                   'category_label_10'
               );";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_29_between_nullable_2000_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_predicate_bench_db(2_000);
    let sql = "SELECT Id FROM dbo.PredT
               WHERE Tag BETWEEN 'category_label_05' AND 'category_label_20'
                 AND (Id % 150) NOT BETWEEN Lo AND Hi;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

fn seed_non_equi_join_db(left_rows: usize, right_rows: usize) -> (Database, SessionId) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.JoinL (Id INT NOT NULL, X INT NULL);
         CREATE TABLE dbo.JoinR (Id INT NOT NULL, Y INT NULL);",
    );
    let lvals: Vec<String> = (1..=left_rows)
        .map(|i| {
            let x = if i % 10 == 0 {
                "NULL".to_string()
            } else {
                (i * 3).to_string()
            };
            format!("({i}, {x})")
        })
        .collect();
    exec_sql(
        &db,
        sid,
        &format!("INSERT INTO dbo.JoinL (Id, X) VALUES {};", lvals.join(",")),
    );
    let rvals: Vec<String> = (1..=right_rows)
        .map(|i| {
            let y = if i % 10 == 0 {
                "NULL".to_string()
            } else {
                (i * 2).to_string()
            };
            format!("({i}, {y})")
        })
        .collect();
    exec_sql(
        &db,
        sid,
        &format!("INSERT INTO dbo.JoinR (Id, Y) VALUES {};", rvals.join(",")),
    );
    (db, sid)
}

#[divan::bench]
fn bench_30_non_equi_right_join_100x200(bencher: divan::Bencher) {
    let (db, sid) = seed_non_equi_join_db(100, 200);
    let sql = "SELECT l.X, r.Y
               FROM dbo.JoinL l
               RIGHT JOIN dbo.JoinR r ON l.X < r.Y AND r.Y - l.X < 25;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_31_non_equi_full_outer_join_100x200(bencher: divan::Bencher) {
    let (db, sid) = seed_non_equi_join_db(100, 200);
    let sql = "SELECT l.X, r.Y
               FROM dbo.JoinL l
               FULL OUTER JOIN dbo.JoinR r ON l.X < r.Y AND r.Y - l.X < 25;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_32_window_rows_frame_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.WinFrameT (Id INT NOT NULL, Val INT NOT NULL);",
    );
    exec_sql(&db, sid, &seed_int_rows_sql("dbo.WinFrameT", 1_000, 1));
    let sql = "SELECT
                   Id,
                   LAST_VALUE(Val) OVER (ORDER BY Id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) AS PrevVal,
                   FIRST_VALUE(Val) OVER (ORDER BY Id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) AS NextVal,
                   SUM(Val) OVER (ORDER BY Id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) AS PrevSum
               FROM dbo.WinFrameT
               ORDER BY Id;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_33_projected_order_by_decimal_negate_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.OrderPriceT (Price DECIMAL(12, 2) NOT NULL);",
    );
    let mut i = 1usize;
    while i <= 1_000 {
        let end = (i + 499).min(1_000);
        let vals: Vec<String> = (i..=end)
            .map(|k| format!("({}.{:02})", (k * 37) % 10_000, (k * 13) % 100))
            .collect();
        exec_sql(
            &db,
            sid,
            &format!("INSERT INTO dbo.OrderPriceT (Price) VALUES {};", vals.join(",")),
        );
        i = end + 1;
    }
    let sql = "SELECT Price FROM dbo.OrderPriceT GROUP BY Price ORDER BY -Price;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_34_scalar_subquery_correlated_500_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.SqOuter (Id INT NOT NULL);
         CREATE TABLE dbo.SqInner (Id INT NOT NULL, Val INT NOT NULL);",
    );
    exec_sql(
        &db,
        sid,
        "WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.SqOuter (Id) SELECT n FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.SqInner (Id, Val) SELECT n, n * 10 FROM N WHERE n % 2 = 0 OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT o.Id, (SELECT i.Val FROM dbo.SqInner i WHERE i.Id = o.Id) AS InnerVal
               FROM dbo.SqOuter o;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_35_having_sum_and_case_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.HavT (Grp INT NOT NULL, Val INT NULL);",
    );
    exec_sql(
        &db,
        sid,
        "WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.HavT (Grp, Val)
         SELECT n % 100, CASE WHEN n % 5 = 0 THEN NULL ELSE n % 50 END
         FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT Grp, SUM(Val) AS TotalVal, COUNT(Val) AS NonNullCnt
               FROM dbo.HavT
               GROUP BY Grp
               HAVING SUM(Val) > 50 AND CASE Grp % 2 WHEN 0 THEN 1 ELSE 0 END = 1;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_36_cross_apply_1_to_1_500_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.AppOuter (Id INT NOT NULL, Payload NVARCHAR(32) NOT NULL);",
    );
    exec_sql(
        &db,
        sid,
        "WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.AppOuter (Id, Payload) SELECT n, N'row_payload_value' FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT a.Id, a.Payload, x.Doubled
               FROM dbo.AppOuter a
               CROSS APPLY (SELECT a.Id * 2 AS Doubled) x;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_37_outer_apply_sparse_500_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.AppLeft (Id INT NOT NULL, Payload NVARCHAR(32) NOT NULL);
         CREATE TABLE dbo.AppRight (Id INT NOT NULL, Tag NVARCHAR(16) NOT NULL);",
    );
    exec_sql(
        &db,
        sid,
        "WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.AppLeft (Id, Payload) SELECT n, N'left_payload_val' FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.AppRight (Id, Tag) SELECT n, N'hit' FROM N WHERE n % 5 = 0 OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT l.Id, r.Tag
               FROM dbo.AppLeft l
               OUTER APPLY (SELECT rr.Tag FROM dbo.AppRight rr WHERE rr.Id = l.Id) r;";
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_38_btree_seek_varchar_10000_entries(bencher: divan::Bencher) {
    let mut idx = BTreeIndex::new(vec![0], true, true);
    for i in 0..10_000i32 {
        idx.insert_key(
            i as usize,
            IndexKey::new(vec![Value::VarChar(format!("Item_{i:05}"))]),
        )
        .expect("insert varchar key");
    }
    let needle = Value::VarChar("item_07500   ".to_string());
    bencher.bench_local(|| {
        black_box(idx.seek(&needle).is_some());
    });
}

#[divan::bench]
fn bench_39_btree_seek_range_composite_5000_entries(bencher: divan::Bencher) {
    let mut idx = BTreeIndex::new(vec![0, 1], true, true);
    for a in 0..500i32 {
        for b in 0..10i32 {
            idx.insert_key(
                (a * 10 + b) as usize,
                IndexKey::new(vec![Value::Int(a), Value::Int(b)]),
            )
            .expect("insert composite key");
        }
    }
    let lo = Value::Int(200);
    let hi = Value::Int(210);
    bencher.bench_local(|| {
        black_box(idx.seek_range(Some(&lo), Some(&hi)).len());
    });
}

#[divan::bench]
fn bench_40_btree_seek_range_full_10000_entries(bencher: divan::Bencher) {
    let mut idx = BTreeIndex::new(vec![0], true, true);
    for i in 0..10_000i32 {
        idx.insert_key(i as usize, IndexKey::new(vec![Value::Int(i)]))
            .expect("insert key");
    }
    bencher.bench_local(|| {
        black_box(idx.seek_range(None, None).len());
    });
}

#[divan::bench]
fn bench_42_btree_seek_range_indices_full_10000_entries(bencher: divan::Bencher) {
    let mut idx = BTreeIndex::new(vec![0], true, true);
    for i in 0..10_000i32 {
        idx.insert_key(i as usize, IndexKey::new(vec![Value::Int(i)]))
            .expect("insert key");
    }
    bencher.bench_local(|| {
        black_box(idx.seek_range_indices(None, None).len());
    });
}

#[divan::bench]
fn bench_41_persistent_db_varchar_index_seek_1000_rows(bencher: divan::Bencher) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tsql_lite_core::PersistentDatabase::new_persistent(dir.path()).expect("open db");
    let sid = db.create_session();
    db.execute_session_batch_sql(
        sid,
        "CREATE TABLE dbo.IdxStrT (Id INT NOT NULL, Name VARCHAR(50) NOT NULL);
         CREATE INDEX IX_IdxStrT_Name ON dbo.IdxStrT (Name);",
    )
    .expect("ddl");
    let mut i = 1usize;
    while i <= 1_000 {
        let end = (i + 499).min(1_000);
        let vals: Vec<String> = (i..=end)
            .map(|k| format!("({k}, 'Customer_{k:05}')"))
            .collect();
        db.execute_session_batch_sql(
            sid,
            &format!(
                "INSERT INTO dbo.IdxStrT (Id, Name) VALUES {};",
                vals.join(",")
            ),
        )
        .expect("insert");
        i = end + 1;
    }
    bencher.bench_local(|| {
        black_box(
            db.execute_session_batch_sql(
                sid,
                "SELECT Id FROM dbo.IdxStrT WHERE Name = 'customer_00750   ';",
            )
            .expect("query")
            .map_or(0, |r| r.rows.len()),
        )
    });
}

#[divan::bench]
fn bench_43_try_catch_in_tx_50_loops_no_triggers(bencher: divan::Bencher) {
    let mut sql = String::from("BEGIN TRAN;\n");
    for _ in 0..50 {
        sql.push_str(
            "BEGIN TRY SELECT 1 AS Ok; END TRY BEGIN CATCH SELECT 0 AS Err; END CATCH;\n",
        );
    }
    sql.push_str("COMMIT TRAN;\n");
    bencher
        .with_inputs(|| {
            let (db, sid) = new_db_and_session();
            let mut ddl = String::new();
            for t in 0..50 {
                ddl.push_str(&format!(
                    "CREATE TABLE dbo.TcB_{t} (Id INT PRIMARY KEY, Val VARCHAR(32) NOT NULL);\n"
                ));
            }
            exec_sql(&db, sid, &ddl);
            (db, sid)
        })
        .bench_refs(|(db, sid)| {
            exec_sql(db, *sid, &sql);
        });
}

#[divan::bench]
fn bench_44_try_catch_in_tx_50_loops_persistent_no_triggers(bencher: divan::Bencher) {
    let mut sql = String::from("BEGIN TRAN;\n");
    for _ in 0..50 {
        sql.push_str(
            "BEGIN TRY SELECT 1 AS Ok; END TRY BEGIN CATCH SELECT 0 AS Err; END CATCH;\n",
        );
    }
    sql.push_str("COMMIT TRAN;\n");
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tsql_lite_core::PersistentDatabase::new_persistent(dir.path()).expect("open db");
    let sid = db.create_session();
    let mut ddl = String::new();
    for t in 0..20 {
        ddl.push_str(&format!(
            "CREATE TABLE dbo.PTcB_{t} (Id INT PRIMARY KEY, Val VARCHAR(32) NOT NULL);\n"
        ));
    }
    db.execute_session_batch_sql(sid, &ddl).expect("ddl");
    for t in 0..20 {
        let vals: Vec<String> = (0..50).map(|r| format!("({r}, 'payload_{r}')")).collect();
        db.execute_session_batch_sql(
            sid,
            &format!("INSERT INTO dbo.PTcB_{t} VALUES {};", vals.join(",")),
        )
        .expect("insert");
    }
    bencher.bench_local(|| {
        db.execute_session_batch_sql(sid, &sql).expect("exec");
    });
}

fn seed_subquery_bench_pair(
    outer_rows: usize,
    inner_rows: usize,
    index_inner_key: bool,
) -> (tsql_lite_core::Database, tsql_lite_core::SessionId) {
    let (db, sid) = new_db_and_session();
    let idx_ddl = if index_inner_key {
        "CREATE INDEX IX_SbInner_Key ON dbo.SbInner (Grp, Id);"
    } else {
        ""
    };
    exec_sql(
        &db,
        sid,
        &format!(
            "CREATE TABLE dbo.SbOuter (Id INT NOT NULL, Grp INT NOT NULL, Val INT NOT NULL);
             CREATE TABLE dbo.SbInner (Id INT NOT NULL, Grp INT NOT NULL, Val INT NOT NULL);
             {idx_ddl}"
        ),
    );
    exec_sql(
        &db,
        sid,
        &format!(
            "WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < {outer_rows})
             INSERT INTO dbo.SbOuter (Id, Grp, Val)
             SELECT n, (n % 25) + 1, n * 3 FROM N OPTION (MAXRECURSION 0);
             WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < {inner_rows})
             INSERT INTO dbo.SbInner (Id, Grp, Val)
             SELECT n, (n % 25) + 1, n * 2 FROM N OPTION (MAXRECURSION 0);"
        ),
    );
    (db, sid)
}

#[divan::bench]
fn bench_45_scalar_subquery_correlated_where_agg_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE o.Val > (
                   SELECT AVG(i.Val) FROM dbo.SbInner i WHERE i.Grp = o.Grp
               );";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_46_scalar_subquery_uncorrelated_from_table_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    // Uncorrelated scalar subquery with a FROM clause misses is_uncorrelated()'s
    // `from_clause.is_none()` gate in predicates.rs and re-executes per outer row.
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE o.Val > (SELECT AVG(i.Val) FROM dbo.SbInner i);";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_47_scalar_subquery_correlated_indexed_500_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.SqIdxOuter (Id INT NOT NULL);
         CREATE TABLE dbo.SqIdxInner (Id INT PRIMARY KEY, Val INT NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.SqIdxOuter (Id) SELECT n FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.SqIdxInner (Id, Val)
         SELECT n, n * 10 FROM N WHERE n % 2 = 0 OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT o.Id, (SELECT i.Val FROM dbo.SqIdxInner i WHERE i.Id = o.Id) AS InnerVal
               FROM dbo.SqIdxOuter o;";
    assert_eq!(query_rows(&db, sid, sql), 500);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_48_exists_correlated_non_equi_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    // Non-equi predicate bails out of try_build_hash_semi_join and hits short-circuit eval_exists.
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE EXISTS (
                   SELECT 1 FROM dbo.SbInner i WHERE i.Val > o.Val
               );";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_49_exists_correlated_or_where_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    // Outer OR bypasses split_and_owned() in filter.rs even though EXISTS is an equi-join.
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE o.Id = -1 OR EXISTS (
                   SELECT 1 FROM dbo.SbInner i WHERE i.Grp = o.Grp
               );";
    assert_eq!(query_rows(&db, sid, sql), 500);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_50_exists_correlated_group_by_having_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    // GROUP BY / HAVING bails out of hash semi-join AND drops eval_exists short-circuiting.
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE EXISTS (
                   SELECT i.Grp
                   FROM dbo.SbInner i
                   WHERE i.Grp = o.Grp
                   GROUP BY i.Grp
                   HAVING COUNT(*) >= 5
               );";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_51_in_subquery_correlated_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    // Correlated IN bails out of try_build_hash_in_subquery into eval_in_subquery.
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE o.Id IN (
                   SELECT i.Id FROM dbo.SbInner i WHERE i.Grp = o.Grp
               );";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_52_in_subquery_uncorrelated_or_where_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    // Outer OR bypasses try_build_hash_in_subquery even though the IN subquery is uncorrelated.
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE o.Id = -1 OR o.Id IN (
                   SELECT i.Id FROM dbo.SbInner i WHERE i.Val > 100
               );";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_53_quantified_all_subquery_uncorrelated_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, false);
    // Quantified ALL/ANY/SOME always routes through eval_quantified_subquery (linear scan per row).
    let sql = "SELECT o.Id
               FROM dbo.SbOuter o
               WHERE o.Val > ALL (SELECT i.Val FROM dbo.SbInner i);";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_54_cross_apply_table_top1_order_by_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, true);
    // Real inner table scan + ORDER BY + TOP 1 inside CROSS APPLY (bench_36 has no inner table).
    let sql = "SELECT o.Id, x.TopVal
               FROM dbo.SbOuter o
               CROSS APPLY (
                   SELECT TOP 1 i.Val AS TopVal
                   FROM dbo.SbInner i
                   WHERE i.Grp = o.Grp
                   ORDER BY i.Val DESC
               ) x;";
    assert_eq!(query_rows(&db, sid, sql), 500);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_55_outer_apply_indexed_fanout_500_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.AfLeft (Id INT NOT NULL, Grp INT NOT NULL);
         CREATE TABLE dbo.AfRight (Id INT PRIMARY KEY, Grp INT NOT NULL, Tag INT NOT NULL);
         CREATE INDEX IX_AfRight_Grp ON dbo.AfRight (Grp);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.AfLeft (Id, Grp) SELECT n, n % 100 FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 300)
         INSERT INTO dbo.AfRight (Id, Grp, Tag) SELECT n, n % 100, n * 7 FROM N OPTION (MAXRECURSION 0);",
    );
    // Indexed 1:N fan-out (3 rows per outer row) hitting execute_apply's multi-row clone branch.
    let sql = "SELECT l.Id, r.Tag
               FROM dbo.AfLeft l
               OUTER APPLY (
                   SELECT rr.Tag FROM dbo.AfRight rr WHERE rr.Grp = l.Grp
               ) r;";
    assert_eq!(query_rows(&db, sid, sql), 1500);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_56_nested_2level_correlated_exists_200_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.NstOuter (Id INT NOT NULL, Grp INT NOT NULL);
         CREATE TABLE dbo.NstMid (Id INT NOT NULL, Grp INT NOT NULL, SubGrp INT NOT NULL);
         CREATE TABLE dbo.NstInner (Id INT NOT NULL, SubGrp INT NOT NULL, Val INT NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 200)
         INSERT INTO dbo.NstOuter (Id, Grp) SELECT n, (n % 20) + 1 FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 100)
         INSERT INTO dbo.NstMid (Id, Grp, SubGrp)
         SELECT n, (n % 20) + 1, (n % 10) + 1 FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 100)
         INSERT INTO dbo.NstInner (Id, SubGrp, Val)
         SELECT n, (n % 10) + 1, n * 5 FROM N OPTION (MAXRECURSION 0);",
    );
    // 2-level nested EXISTS bails out at filter.rs `expr_contains_subquery` and stacks OuterRowGuards.
    let sql = "SELECT o.Id
               FROM dbo.NstOuter o
               WHERE EXISTS (
                   SELECT 1 FROM dbo.NstMid m
                   WHERE m.Grp = o.Grp
                     AND EXISTS (
                         SELECT 1 FROM dbo.NstInner i
                         WHERE i.SubGrp = m.SubGrp AND i.Val > o.Id
                     )
               );";
    assert!(query_rows(&db, sid, sql) > 0);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_57_correlated_update_set_scalar_subquery_500_rows(bencher: divan::Bencher) {
    let (db, sid) = seed_subquery_bench_pair(500, 250, true);
    let sql = "UPDATE dbo.SbOuter
               SET Val = (SELECT SUM(i.Val) FROM dbo.SbInner i WHERE i.Grp = dbo.SbOuter.Grp)
               WHERE EXISTS (SELECT 1 FROM dbo.SbInner i WHERE i.Grp = dbo.SbOuter.Grp);";
    exec_sql(&db, sid, sql);
    bencher.bench_local(|| {
        exec_sql(&db, sid, sql);
    });
}

#[divan::bench]
fn bench_58_scalar_subquery_literal_cache_hit_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = new_db_and_session();
    exec_sql(
        &db,
        sid,
        "CREATE TABLE dbo.LitOuter (Id INT NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.LitOuter (Id) SELECT n FROM N OPTION (MAXRECURSION 0);",
    );
    // Pure literal-only scalar subquery hits subquery_cache (`format!(\"{:?}\")` + lock + clone/row).
    let sql = "SELECT o.Id, (SELECT 42) AS ConstVal FROM dbo.LitOuter o;";
    assert_eq!(query_rows(&db, sid, sql), 1000);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_59_scalar_subquery_correlated_indexed_persistent_500_rows(bencher: divan::Bencher) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tsql_lite_core::PersistentDatabase::new_persistent(dir.path()).expect("open db");
    let sid = db.create_session();
    db.execute_session_batch_sql(
        sid,
        "CREATE TABLE dbo.PSqOuter (Id INT NOT NULL);
         CREATE TABLE dbo.PSqInner (Id INT PRIMARY KEY, Val INT NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.PSqOuter (Id) SELECT n FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.PSqInner (Id, Val)
         SELECT n, n * 10 FROM N WHERE n % 2 = 0 OPTION (MAXRECURSION 0);",
    )
    .expect("seed");
    let sql = "SELECT o.Id, (SELECT i.Val FROM dbo.PSqInner i WHERE i.Id = o.Id) AS InnerVal
               FROM dbo.PSqOuter o;";
    assert_eq!(
        db.execute_session_batch_sql(sid, sql)
            .expect("check")
            .map_or(0, |r| r.rows.len()),
        500
    );
    bencher.bench_local(|| {
        black_box(
            db.execute_session_batch_sql(sid, sql)
                .expect("query")
                .map_or(0, |r| r.rows.len()),
        )
    });
}

fn setup_session(sql: &str) -> (Database, SessionId) {
    let (db, sid) = new_db_and_session();
    exec_sql(&db, sid, sql);
    (db, sid)
}

#[divan::bench]
fn bench_60_json_value_query_modify_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = setup_session(
        "CREATE TABLE dbo.BJson (Id INT PRIMARY KEY, Payload NVARCHAR(MAX) NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.BJson (Id, Payload)
         SELECT n, N'{\"name\":\"item' + CAST(n AS NVARCHAR(10)) + N'\",\"meta\":{\"score\":' + CAST(n % 100 AS NVARCHAR(10)) + N'}}'
         FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT Id,
                      JSON_VALUE(Payload, '$.name') AS Name,
                      JSON_QUERY(Payload, '$.meta') AS Meta,
                      JSON_MODIFY(Payload, '$.meta.score', Id) AS Updated
               FROM dbo.BJson;";
    assert_eq!(query_rows(&db, sid, sql), 1000);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_61_proc_and_sp_executesql_with_declares_100_calls(bencher: divan::Bencher) {
    let (db, sid) = setup_session(
        "CREATE PROCEDURE dbo.BProcDecl @x INT AS
         BEGIN
             IF 1 = 0 DECLARE @unused INT = 0;
             DECLARE @a INT = @x + 1;
             DECLARE @b INT = @a * 2;
             IF @b > 0 BEGIN DECLARE @c INT = @b + 3; SELECT @c; END
         END;",
    );
    let sql = "DECLARE @i INT = 0, @out INT = 0;
               WHILE @i < 100
               BEGIN
                   EXEC dbo.BProcDecl @x = @i;
                   EXEC sp_executesql N'IF 1 = 0 DECLARE @z INT = 0; SET @r = @p + 1;',
                                      N'@p INT, @r INT OUTPUT', @p = @i, @r = @out OUTPUT;
                   SET @i = @i + 1;
               END
               SELECT @out;";
    assert_eq!(query_rows(&db, sid, sql), 1);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_62_union_all_and_union_order_by_2000_rows(bencher: divan::Bencher) {
    let (db, sid) = setup_session(
        "CREATE TABLE dbo.BSetL (Id INT NOT NULL, Val INT NOT NULL);
         CREATE TABLE dbo.BSetR (Id INT NOT NULL, Val INT NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.BSetL (Id, Val) SELECT n, n * 3 FROM N OPTION (MAXRECURSION 0);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.BSetR (Id, Val) SELECT n + 500, n * 5 FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT l.Id AS K, l.Val FROM dbo.BSetL l
               UNION ALL
               SELECT r.Id, r.Val FROM dbo.BSetR r
               ORDER BY l.Id;";
    assert_eq!(query_rows(&db, sid, sql), 2000);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_63_scalar_builtins_isnull_concat_substr_math_hash_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = setup_session(
        "CREATE TABLE dbo.BScalar (Id INT PRIMARY KEY, N INT NULL, S VARCHAR(32) NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.BScalar (Id, N, S)
         SELECT n, CASE WHEN n % 3 = 0 THEN NULL ELSE n END, 'row_' + CAST(n AS VARCHAR(10))
         FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT Id,
                      ISNULL(N, '7') AS V1,
                      CONCAT(S, '-', CAST(Id AS VARCHAR(10))) AS V2,
                      SUBSTRING(S, 1, 5) AS V3,
                      RADIANS(Id) AS V4,
                      DEGREES(Id) AS V5,
                      ABS(-Id) AS V6,
                      ISNUMERIC(S) AS V7,
                      ISDATE('2024-02-29') AS V8,
                      HASHBYTES('SHA2_256', S) AS V9
               FROM dbo.BScalar;";
    assert_eq!(query_rows(&db, sid, sql), 1000);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_64_alter_table_add_drop_constraint_drop_col_50_loops(bencher: divan::Bencher) {
    let (db, sid) = setup_session(
        "CREATE TABLE dbo.BAlter (Id INT PRIMARY KEY, V INT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 500)
         INSERT INTO dbo.BAlter (Id, V) SELECT n, n FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "DECLARE @i INT = 0;
               WHILE @i < 50
               BEGIN
                   ALTER TABLE dbo.BAlter ADD TmpCol INT NOT NULL CONSTRAINT DF_BAlter_Tmp DEFAULT 1;
                   ALTER TABLE dbo.BAlter ALTER COLUMN V INT NOT NULL;
                   ALTER TABLE dbo.BAlter DROP CONSTRAINT DF_BAlter_Tmp;
                   ALTER TABLE dbo.BAlter DROP COLUMN TmpCol;
                   SET @i = @i + 1;
               END
               SELECT COUNT(*) FROM dbo.BAlter;";
    assert_eq!(query_rows(&db, sid, sql), 1);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_65_float_distinct_group_by_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = setup_session(
        "CREATE TABLE dbo.BFlt (Id INT PRIMARY KEY, V FLOAT NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.BFlt (Id, V) SELECT n, CAST((n % 125) * 1.375 AS FLOAT) FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT V, COUNT(*) AS c FROM dbo.BFlt GROUP BY V ORDER BY V;";
    assert_eq!(query_rows(&db, sid, sql), 125);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}

#[divan::bench]
fn bench_66_for_xml_path_1000_rows(bencher: divan::Bencher) {
    let (db, sid) = setup_session(
        "CREATE TABLE dbo.BXml (Id INT PRIMARY KEY, Name NVARCHAR(32) NOT NULL, Note NVARCHAR(32) NULL, Amt INT NOT NULL);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 1000)
         INSERT INTO dbo.BXml (Id, Name, Note, Amt)
         SELECT n, CONCAT('item_', n), CASE WHEN n % 3 = 0 THEN NULL ELSE CONCAT('a&b<', n) END, n * 10
         FROM N OPTION (MAXRECURSION 0);",
    );
    let sql = "SELECT Id AS [@id], Name, Note, Amt FROM dbo.BXml FOR XML PATH('r'), ROOT('rows');";
    assert_eq!(query_rows(&db, sid, sql), 1);
    bencher.bench_local(|| {
        black_box(query_rows(&db, sid, sql));
    });
}
