use super::harness::{DiffStep, DiffSuite, MultiSessionDiffSuite, MultiSessionStep, SessionSlot};

pub fn all_multi_session_suites() -> Vec<MultiSessionDiffSuite> {
    vec![
        table_locking_hints_multi_session_parity(),
        rcsi_non_blocking_reads_parity(),
        snapshot_isolation_mvcc_and_3960_parity(),
        snapshot_isolation_disallowed_3952_parity(),
    ]
}

pub fn all_suites() -> Vec<DiffSuite> {
    vec![
        classic_queries_and_joins(),
        ddl_constraints_and_filtered_indexes(),
        dml_merge_top_pivot_grouping(),
        aggregates_and_window_functions_sql2019(),
        window_functions_sql2022(),
        scalar_strings_math_dates_crypto_sql2019(),
        scalar_sql2022_dates_bitwise_logic(),
        json_and_tvfs_sql2019(),
        json_and_tvfs_sql2022(),
        programmability_triggers_and_transactions(),
        temporal_tables(),
        security_and_permissions(),
        xml_and_openxml(),
        catalog_and_metadata_parity(),
        enterprise_result_sets_schemabinding_ddl_triggers_applock_collation(),
        security_governance_and_query_fidelity(),
        error_number_parity_sql2019(),
        sp_msforeachtable_test_reset_parity(),
        verbatim_definitions_strict_checks_and_hash_in_parity(),
        generic_parity_matrices(),
        fk_set_default_and_unique_batch_parity(),
        view_columns_metadata_parity(),
        fn_listextendedproperty_parity(),
        alias_hides_table_name_parity(),
    ]
}

fn classic_queries_and_joins() -> DiffSuite {
    DiffSuite {
        name: "classic_queries_and_joins",
        category: "Core SQL & Joins",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.Customers (
                CustomerId INT IDENTITY(1,1) PRIMARY KEY,
                FirstName NVARCHAR(50) NOT NULL,
                LastName NVARCHAR(50) NOT NULL,
                Email VARCHAR(100) UNIQUE,
                Phone VARCHAR(20) NULL,
                IsActive BIT NOT NULL DEFAULT 1
            );
            CREATE TABLE dbo.Products (
                ProductId INT PRIMARY KEY,
                Name NVARCHAR(100) NOT NULL,
                Price DECIMAL(10,2) NOT NULL,
                Stock INT NOT NULL DEFAULT 0,
                Category NVARCHAR(50)
            );
            CREATE TABLE dbo.Orders (
                OrderId INT PRIMARY KEY,
                CustomerId INT NOT NULL REFERENCES dbo.Customers(CustomerId),
                TotalAmount DECIMAL(10,2) NOT NULL
            );
            CREATE TABLE dbo.OrderItems (
                OrderId INT NOT NULL REFERENCES dbo.Orders(OrderId),
                ProductId INT NOT NULL REFERENCES dbo.Products(ProductId),
                Quantity INT NOT NULL,
                PRIMARY KEY (OrderId, ProductId)
            );
            CREATE TABLE dbo.Employees (
                EmployeeId INT PRIMARY KEY,
                FirstName NVARCHAR(50) NOT NULL,
                LastName NVARCHAR(50) NOT NULL,
                ManagerId INT NULL,
                Salary DECIMAL(10,2) NOT NULL
            );",
            "SET IDENTITY_INSERT dbo.Customers ON;
            INSERT INTO dbo.Customers (CustomerId, FirstName, LastName, Email, Phone, IsActive) VALUES
                (1, N'Alice', N'Smith', 'alice@example.com', '555-0101', 1),
                (2, N'Bob', N'Jones', 'bob@example.com', NULL, 1),
                (3, N'Carol', N'Lee', 'carol@example.com', '555-0103', 0);
            SET IDENTITY_INSERT dbo.Customers OFF;
            INSERT INTO dbo.Products VALUES
                (1, N'Laptop Pro', 1200.00, 10, N'Electronics'),
                (2, N'Mouse', 25.50, 50, N'Electronics'),
                (3, N'Desk Chair', 300.00, 5, N'Furniture');
            INSERT INTO dbo.Orders VALUES
                (100, 1, 1225.50),
                (101, 2, 300.00);
            INSERT INTO dbo.OrderItems VALUES
                (100, 1, 1),
                (100, 2, 1),
                (101, 3, 1);
            INSERT INTO dbo.Employees VALUES
                (1, N'Dana', N'Boss', NULL, 150000.00),
                (2, N'Evan', N'Dev', 1, 110000.00);",
            "CREATE VIEW dbo.vCustomerOrders AS
            SELECT c.CustomerId, c.FirstName, COUNT(o.OrderId) AS OrderCount, COALESCE(SUM(o.TotalAmount), 0) AS TotalSpent
            FROM dbo.Customers c
            LEFT JOIN dbo.Orders o ON c.CustomerId = o.CustomerId
            GROUP BY c.CustomerId, c.FirstName;",
        ],
        steps: &[
            DiffStep::Query {
                label: "literals_and_arithmetic",
                sql: "SELECT 1 AS n, 'hello' AS s, 1 + 2 * 3 / 2 AS r, NULL AS nil, CAST('123' AS INT) AS ci;",
                ordered: true,
            },
            DiffStep::Query {
                label: "basic_aggregates_and_distinct",
                sql: "SELECT COUNT(*) AS c, COUNT(DISTINCT Category) AS dc, MIN(Price) AS minp, MAX(Price) AS maxp, SUM(Price) AS sump FROM dbo.Products;",
                ordered: true,
            },
            DiffStep::Query {
                label: "group_by_and_having",
                sql: "SELECT Category, COUNT(*) AS cnt FROM dbo.Products GROUP BY Category HAVING COUNT(*) >= 1 ORDER BY Category;",
                ordered: true,
            },
            DiffStep::Query {
                label: "inner_left_self_joins",
                sql: "SELECT e.FirstName, m.FirstName AS Manager FROM dbo.Employees e LEFT JOIN dbo.Employees m ON e.ManagerId = m.EmployeeId ORDER BY e.EmployeeId;",
                ordered: true,
            },
            DiffStep::Query {
                label: "view_query",
                sql: "SELECT CustomerId, FirstName, OrderCount, TotalSpent FROM dbo.vCustomerOrders ORDER BY CustomerId;",
                ordered: true,
            },
            DiffStep::Query {
                label: "correlated_subquery_and_exists",
                sql: "SELECT p.Name, (SELECT COALESCE(SUM(Quantity), 0) FROM dbo.OrderItems oi WHERE oi.ProductId = p.ProductId) AS QtySold
                      FROM dbo.Products p
                      WHERE EXISTS (SELECT 1 FROM dbo.OrderItems oi WHERE oi.ProductId = p.ProductId)
                      ORDER BY p.ProductId;",
                ordered: true,
            },
            DiffStep::Query {
                label: "case_coalesce_isnull_like_offset",
                sql: "SELECT Name,
                             CASE WHEN Price > 500 THEN 'Pro' WHEN Price > 100 THEN 'Mid' ELSE 'Budget' END AS Tier
                      FROM dbo.Products
                      WHERE Name LIKE 'Laptop%' OR Price < 400
                      ORDER BY ProductId
                      OFFSET 1 ROWS FETCH NEXT 2 ROWS ONLY;",
                ordered: true,
            },
            DiffStep::ExpectErr {
                label: "err_missing_table",
                sql: "SELECT * FROM dbo.DoesNotExist;",
            },
            DiffStep::ExpectErr {
                label: "err_missing_column",
                sql: "SELECT FakeCol FROM dbo.Customers;",
            },
            DiffStep::ExpectErr {
                label: "err_divide_by_zero",
                sql: "SELECT 1 / 0;",
            },
            DiffStep::ExpectErr {
                label: "err_invalid_cast",
                sql: "SELECT CAST('not_a_number' AS INT);",
            },
            DiffStep::ExpectErr {
                label: "err_syntax",
                sql: "SELECT FROM WHERE;",
            },
        ],
    }
}

fn ddl_constraints_and_filtered_indexes() -> DiffSuite {
    DiffSuite {
        name: "ddl_constraints_and_filtered_indexes",
        category: "DDL, Constraints & Filtered Indexes",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TYPE dbo.AccountCode FROM VARCHAR(20) NOT NULL;
            CREATE TABLE dbo.Parents (Id INT PRIMARY KEY);
            INSERT INTO dbo.Parents VALUES (1), (2);
            CREATE TABLE dbo.Accounts (
                Id INT PRIMARY KEY,
                ParentId INT NULL,
                ExtCode VARCHAR(20) NULL,
                IsDeleted BIT NOT NULL,
                Amount INT NOT NULL,
                RowVer ROWVERSION,
                CONSTRAINT CK_Accounts_Amount CHECK (Amount > 0),
                CONSTRAINT FK_Accounts_Parent FOREIGN KEY (ParentId) REFERENCES dbo.Parents(Id) ON DELETE SET NULL
            );
            CREATE UNIQUE INDEX IX_Accounts_ActiveExt
                ON dbo.Accounts (ExtCode)
                WHERE ExtCode IS NOT NULL AND IsDeleted = 0;",
        ],
        steps: &[
            DiffStep::ExecOk {
                label: "filtered_index_allows_nulls_and_deleted_dups",
                sql: "INSERT INTO dbo.Accounts (Id, ParentId, ExtCode, IsDeleted, Amount) VALUES
                        (1, 1, NULL, 0, 10),
                        (2, 1, NULL, 0, 20),
                        (3, 2, 'EXT1', 1, 30),
                        (4, 2, 'EXT1', 1, 40),
                        (5, 1, 'EXT1', 0, 50);",
            },
            DiffStep::ExpectErr {
                label: "filtered_index_rejects_active_dup_insert",
                sql: "INSERT INTO dbo.Accounts (Id, ParentId, ExtCode, IsDeleted, Amount) VALUES (6, 1, 'EXT1', 0, 60);",
            },
            DiffStep::ExpectErr {
                label: "filtered_index_rejects_active_dup_update",
                sql: "UPDATE dbo.Accounts SET IsDeleted = 0 WHERE Id = 3;",
            },
            DiffStep::ExecOk {
                label: "fk_on_delete_set_null",
                sql: "DELETE FROM dbo.Parents WHERE Id = 2;",
            },
            DiffStep::Query {
                label: "verify_fk_set_null_applied",
                sql: "SELECT Id, ParentId FROM dbo.Accounts WHERE Id IN (3, 4) ORDER BY Id;",
                ordered: true,
            },
            DiffStep::ExecOk {
                label: "nocheck_allows_violating_row",
                sql: "ALTER TABLE dbo.Accounts NOCHECK CONSTRAINT CK_Accounts_Amount;
                      INSERT INTO dbo.Accounts (Id, ParentId, ExtCode, IsDeleted, Amount) VALUES (7, 1, 'EXT2', 0, -99);",
            },
            DiffStep::ExpectErr {
                label: "with_check_rejects_existing_violation",
                sql: "ALTER TABLE dbo.Accounts WITH CHECK CHECK CONSTRAINT CK_Accounts_Amount;",
            },
            DiffStep::ExecOk {
                label: "fix_row_then_with_check_succeeds",
                sql: "UPDATE dbo.Accounts SET Amount = 99 WHERE Id = 7;
                      ALTER TABLE dbo.Accounts WITH CHECK CHECK CONSTRAINT CK_Accounts_Amount;",
            },
            DiffStep::ExpectErr {
                label: "rowversion_rejects_explicit_update",
                sql: "UPDATE dbo.Accounts SET RowVer = 0x0000000000000001 WHERE Id = 1;",
            },
            DiffStep::Query {
                label: "scalar_udt_variable_and_table_column",
                sql: "DECLARE @code dbo.AccountCode = 'ACC-01';
                      DECLARE @t TABLE (C dbo.AccountCode);
                      INSERT INTO @t VALUES (@code);
                      SELECT @code, C FROM @t;",
                ordered: true,
            },
        ],
    }
}

fn dml_merge_top_pivot_grouping() -> DiffSuite {
    DiffSuite {
        name: "dml_merge_top_pivot_grouping",
        category: "DML, MERGE, TOP, PIVOT & GROUPING SETS",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.Target (Id INT PRIMARY KEY, Val VARCHAR(20));
            INSERT INTO dbo.Target VALUES (1, 'old1'), (2, 'old2'), (3, 'remove_me');
            CREATE TABLE dbo.Source (Id INT PRIMARY KEY, Val VARCHAR(20));
            INSERT INTO dbo.Source VALUES (1, 'new1'), (4, 'ins4');
            CREATE TABLE dbo.Scores (Id INT PRIMARY KEY, Dept VARCHAR(10), Qtr VARCHAR(2), Amt INT);
            INSERT INTO dbo.Scores VALUES
                (1, 'A', 'Q1', 100), (2, 'A', 'Q2', 200),
                (3, 'B', 'Q1', 200), (4, 'B', 'Q2', 50);",
        ],
        steps: &[
            DiffStep::Query {
                label: "merge_with_output_action",
                sql: "MERGE dbo.Target AS t
                      USING dbo.Source AS s ON t.Id = s.Id
                      WHEN MATCHED THEN UPDATE SET t.Val = s.Val
                      WHEN NOT MATCHED BY TARGET THEN INSERT (Id, Val) VALUES (s.Id, s.Val)
                      WHEN NOT MATCHED BY SOURCE AND t.Id = 3 THEN DELETE
                      OUTPUT $action AS Act, COALESCE(inserted.Id, deleted.Id) AS RowId;",
                ordered: false,
            },
            DiffStep::Query {
                label: "top_with_ties",
                sql: "SELECT TOP (1) WITH TIES Id, Amt FROM dbo.Scores ORDER BY Amt DESC;",
                ordered: false,
            },
            DiffStep::Query {
                label: "top_percent",
                sql: "SELECT TOP (50) PERCENT Id FROM dbo.Scores ORDER BY Id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "pivot_and_unpivot",
                sql: "SELECT Dept, Q1, Q2
                      FROM (SELECT Dept, Qtr, Amt FROM dbo.Scores) src
                      PIVOT (SUM(Amt) FOR Qtr IN ([Q1], [Q2])) p
                      ORDER BY Dept;",
                ordered: true,
            },
            DiffStep::Query {
                label: "grouping_sets_rollup",
                sql:
                    "SELECT Dept, Qtr, SUM(Amt) AS Total, GROUPING(Dept) AS gD, GROUPING(Qtr) AS gQ
                      FROM dbo.Scores
                      GROUP BY ROLLUP (Dept, Qtr);",
                ordered: false,
            },
            DiffStep::Query {
                label: "recursive_cte",
                sql: "WITH Nums(n) AS (
                          SELECT 1
                          UNION ALL
                          SELECT n + 1 FROM Nums WHERE n < 5
                      )
                      SELECT n FROM Nums ORDER BY n;",
                ordered: true,
            },
        ],
    }
}

fn aggregates_and_window_functions_sql2019() -> DiffSuite {
    DiffSuite {
        name: "aggregates_and_window_functions_sql2019",
        category: "Aggregates & Window Functions (SQL 2019+)",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.Nums (Grp VARCHAR(1), Ord INT, Val INT NULL);
            INSERT INTO dbo.Nums VALUES
                ('A', 1, 2), ('A', 2, 4), ('A', 3, 4), ('A', 4, 4),
                ('A', 5, 5), ('A', 6, 5), ('A', 7, 7), ('A', 8, 9), ('A', 9, NULL),
                ('B', 1, 10), ('B', 2, 20);",
        ],
        steps: &[
            DiffStep::Query {
                label: "count_big_stats_checksum_distinct",
                sql: "SELECT
                        Grp,
                        COUNT_BIG(*) AS c_all,
                        COUNT_BIG(DISTINCT Val) AS c_dist,
                        SUM(DISTINCT Val) AS s_dist,
                        AVG(DISTINCT Val) AS a_dist,
                        STDEV(Val) AS sd,
                        STDEVP(Val) AS sdp,
                        VAR(Val) AS v,
                        VARP(Val) AS vp,
                        CHECKSUM_AGG(Val) AS chk
                      FROM dbo.Nums
                      GROUP BY Grp
                      ORDER BY Grp;",
                ordered: true,
            },
            DiffStep::Query {
                label: "string_agg_within_group",
                sql: "SELECT Grp, STRING_AGG(CAST(Val AS VARCHAR(10)), ',') WITHIN GROUP (ORDER BY Ord) AS Joined
                      FROM dbo.Nums
                      WHERE Val IS NOT NULL
                      GROUP BY Grp
                      ORDER BY Grp;",
                ordered: true,
            },
            DiffStep::Query {
                label: "window_ranking_and_cume_dist",
                sql: "SELECT
                        Ord,
                        ROW_NUMBER() OVER (ORDER BY Val) AS rn,
                        RANK() OVER (ORDER BY Val) AS rnk,
                        DENSE_RANK() OVER (ORDER BY Val) AS drnk,
                        PERCENT_RANK() OVER (ORDER BY Val) AS pr,
                        CUME_DIST() OVER (ORDER BY Val) AS cd,
                        LAG(Val, 1, -1) OVER (ORDER BY Ord) AS prev_v,
                        LEAD(Val, 1, -1) OVER (ORDER BY Ord) AS next_v
                      FROM dbo.Nums
                      WHERE Grp = 'A' AND Val IS NOT NULL
                      ORDER BY Ord;",
                ordered: true,
            },
        ],
    }
}

fn window_functions_sql2022() -> DiffSuite {
    DiffSuite {
        name: "window_functions_sql2022",
        category: "Window Functions (SQL 2022)",
        min_sql_version: 16,
        setup_batches: &[
            "CREATE TABLE dbo.Series (Grp VARCHAR(1), Ord INT, Val INT NULL);
            INSERT INTO dbo.Series VALUES
                ('A', 1, 10), ('A', 2, NULL), ('A', 3, NULL), ('A', 4, 40),
                ('B', 1, NULL), ('B', 2, 20), ('B', 3, 30);",
        ],
        steps: &[
            DiffStep::Query {
                label: "ignore_nulls_and_respect_nulls",
                sql: "SELECT
                        Grp,
                        Ord,
                        LAG(Val) IGNORE NULLS OVER (PARTITION BY Grp ORDER BY Ord) AS lag_ign,
                        LEAD(Val) IGNORE NULLS OVER (PARTITION BY Grp ORDER BY Ord) AS lead_ign,
                        FIRST_VALUE(Val) IGNORE NULLS OVER (PARTITION BY Grp ORDER BY Ord ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS fv_ign,
                        LAST_VALUE(Val) IGNORE NULLS OVER (PARTITION BY Grp ORDER BY Ord ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS lv_ign
                      FROM dbo.Series
                      ORDER BY Grp, Ord;",
                ordered: true,
            },
            DiffStep::Query {
                label: "named_window_clause",
                sql: "SELECT
                        Grp,
                        Ord,
                        SUM(COALESCE(Val, 0)) OVER w_grp AS grp_sum,
                        SUM(COALESCE(Val, 0)) OVER w_run AS run_sum,
                        ROW_NUMBER() OVER (w_grp ORDER BY Ord DESC) AS rev_rn
                      FROM dbo.Series
                      WINDOW
                        w_grp AS (PARTITION BY Grp),
                        w_run AS (w_grp ORDER BY Ord ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)
                      ORDER BY Grp, Ord;",
                ordered: true,
            },
        ],
    }
}

fn scalar_strings_math_dates_crypto_sql2019() -> DiffSuite {
    DiffSuite {
        name: "scalar_strings_math_dates_crypto_sql2019",
        category: "Scalar Built-ins (SQL 2019+)",
        min_sql_version: 15,
        setup_batches: &[],
        steps: &[
            DiffStep::Query {
                label: "string_functions",
                sql: "SELECT
                        LEN('hello   '),
                        DATALENGTH('hello   '),
                        SUBSTRING('abcdef', 2, 3),
                        CHARINDEX('cd', 'abcdef'),
                        STUFF('abcdef', 2, 3, 'XY'),
                        TRANSLATE('2*[3+4]/{7-2}', '[]{}', '()()'),
                        CONCAT_WS('-', 'a', NULL, 'b', 'c'),
                        QUOTENAME('my]col'),
                        PARSENAME('srv.db.sch.obj', 1),
                        PARSENAME('srv.db.sch.obj', 2),
                        SOUNDEX('Smith'),
                        DIFFERENCE('Smith', 'Smythe');",
                ordered: true,
            },
            DiffStep::Query {
                label: "math_functions",
                sql: "SELECT
                        ABS(-42),
                        CEILING(4.2),
                        FLOOR(4.8),
                        ROUND(123.456, 2),
                        SIGN(-10),
                        POWER(2, 10),
                        SQRT(81),
                        SQUARE(9);",
                ordered: true,
            },
            DiffStep::Query {
                label: "datetime_constructors_and_arithmetic",
                sql: "SELECT
                        DATEFROMPARTS(2025, 6, 15),
                        TIMEFROMPARTS(14, 30, 15, 500, 3),
                        SMALLDATETIMEFROMPARTS(2025, 6, 15, 9, 45),
                        DATETIME2FROMPARTS(2025, 6, 15, 14, 30, 15, 5, 1),
                        DATETIMEOFFSETFROMPARTS(2025, 6, 15, 14, 30, 15, 0, -5, 0, 0),
                        EOMONTH('2024-02-10'),
                        DATEDIFF(day, '2025-01-01', '2025-01-11'),
                        DATEDIFF_BIG(second, '2025-01-01 00:00:00', '2025-01-01 00:01:30');",
                ordered: true,
            },
            DiffStep::Query {
                label: "compress_decompress_and_hashbytes",
                sql: "SELECT
                        CAST(DECOMPRESS(COMPRESS('hello gzip roundtrip')) AS VARCHAR(MAX)),
                        HASHBYTES('MD5', 'hello'),
                        HASHBYTES('SHA1', 'hello'),
                        HASHBYTES('SHA2_256', 'hello'),
                        HASHBYTES('SHA2_512', 'hello'),
                        HASHBYTES('SHA2_256', N'hello');",
                ordered: true,
            },
            DiffStep::Query {
                label: "logic_choose_iif_nullif",
                sql: "SELECT
                        CHOOSE(2, 'alpha', 'beta', 'gamma'),
                        IIF(10 > 5, 'yes', 'no'),
                        NULLIF(5, 5),
                        NULLIF(5, 6),
                        ISNUMERIC('123.45'),
                        ISNUMERIC('abc');",
                ordered: true,
            },
        ],
    }
}

fn scalar_sql2022_dates_bitwise_logic() -> DiffSuite {
    DiffSuite {
        name: "scalar_sql2022_dates_bitwise_logic",
        category: "Scalar Built-ins (SQL 2022)",
        min_sql_version: 16,
        setup_batches: &[],
        steps: &[
            DiffStep::Query {
                label: "datetrunc_and_date_bucket",
                sql: "SELECT
                        DATETRUNC(year, CAST('2025-06-15 14:35:22' AS DATETIME2)),
                        DATETRUNC(quarter, CAST('2025-06-15 14:35:22' AS DATETIME2)),
                        DATETRUNC(month, CAST('2025-06-15 14:35:22' AS DATETIME2)),
                        DATETRUNC(day, CAST('2025-06-15 14:35:22' AS DATETIME2)),
                        DATETRUNC(hour, CAST('2025-06-15 14:35:22' AS DATETIME2)),
                        DATE_BUCKET(day, 7, CAST('2025-01-15' AS DATE), CAST('2025-01-01' AS DATE)),
                        DATE_BUCKET(hour, 4, CAST('2025-01-01 11:20:00' AS DATETIME2), CAST('2025-01-01 00:00:00' AS DATETIME2));",
                ordered: true,
            },
            DiffStep::Query {
                label: "bitwise_sql2022",
                sql: "SELECT
                        LEFT_SHIFT(1, 4),
                        RIGHT_SHIFT(32, 3),
                        BIT_COUNT(CAST(21 AS INT)),
                        GET_BIT(CAST(21 AS INT), 0),
                        GET_BIT(CAST(21 AS INT), 1),
                        GET_BIT(CAST(21 AS INT), 2),
                        SET_BIT(CAST(0 AS INT), 3),
                        SET_BIT(CAST(15 AS INT), 1, 0);",
                ordered: true,
            },
            DiffStep::Query {
                label: "is_distinct_from_greatest_least",
                sql: "SELECT
                        CASE WHEN NULL IS DISTINCT FROM NULL THEN 1 ELSE 0 END,
                        CASE WHEN NULL IS NOT DISTINCT FROM NULL THEN 1 ELSE 0 END,
                        CASE WHEN 1 IS DISTINCT FROM NULL THEN 1 ELSE 0 END,
                        CASE WHEN 5 IS NOT DISTINCT FROM 5 THEN 1 ELSE 0 END,
                        GREATEST(10, 30, 20),
                        LEAST(10, 30, 20);",
                ordered: true,
            },
        ],
    }
}

fn json_and_tvfs_sql2019() -> DiffSuite {
    DiffSuite {
        name: "json_and_tvfs_sql2019",
        category: "JSON & Built-in TVFs (SQL 2019+)",
        min_sql_version: 15,
        setup_batches: &[],
        steps: &[
            DiffStep::Query {
                label: "json_value_query_modify_isjson",
                sql: "SELECT
                        JSON_VALUE('{\"a\":1,\"b\":{\"c\":\"hi\"}}', '$.b.c'),
                        JSON_QUERY('{\"arr\":[1,2,3]}', '$.arr'),
                        JSON_MODIFY('{\"x\":1}', '$.x', 2),
                        ISJSON('{\"a\":1}'),
                        ISJSON('not json');",
                ordered: true,
            },
            DiffStep::Query {
                label: "openjson_with_schema",
                sql: "SELECT Id, Name
                      FROM OPENJSON('[{\"id\":1,\"name\":\"A\"},{\"id\":2,\"name\":\"B\"}]')
                      WITH (Id INT '$.id', Name VARCHAR(20) '$.name')
                      ORDER BY Id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "string_split_basic",
                sql: "SELECT value FROM STRING_SPLIT('red,green,blue', ',') ORDER BY value;",
                ordered: true,
            },
        ],
    }
}

fn json_and_tvfs_sql2022() -> DiffSuite {
    DiffSuite {
        name: "json_and_tvfs_sql2022",
        category: "JSON & Built-in TVFs (SQL 2022)",
        min_sql_version: 16,
        setup_batches: &[],
        steps: &[
            DiffStep::Query {
                label: "json_object_array_path_exists_isjson2",
                sql: "SELECT
                        JSON_OBJECT('a': 1, 'b': NULL NULL ON NULL),
                        JSON_OBJECT('a': 1, 'b': NULL ABSENT ON NULL),
                        JSON_ARRAY(1, NULL, 'x' ABSENT ON NULL),
                        JSON_ARRAY(1, NULL, 'x' NULL ON NULL),
                        JSON_PATH_EXISTS('{\"a\":{\"b\":1}}', '$.a.b'),
                        JSON_PATH_EXISTS('{\"a\":{\"b\":1}}', '$.a.z'),
                        ISJSON('{\"a\":1}', OBJECT),
                        ISJSON('[1,2]', ARRAY),
                        ISJSON('42', SCALAR);",
                ordered: true,
            },
            DiffStep::Query {
                label: "generate_series_and_string_split_ordinal",
                sql: "SELECT value FROM GENERATE_SERIES(1, 9, 2) ORDER BY value;",
                ordered: true,
            },
            DiffStep::Query {
                label: "string_split_with_ordinal",
                sql: "SELECT value, ordinal FROM STRING_SPLIT('x,y,z', ',', 1) ORDER BY ordinal;",
                ordered: true,
            },
        ],
    }
}

fn programmability_triggers_and_transactions() -> DiffSuite {
    DiffSuite {
        name: "programmability_triggers_and_transactions",
        category: "Programmability, Triggers & Transactions",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TYPE dbo.IntList AS TABLE (Val INT);
            CREATE SEQUENCE dbo.SeqOrder AS INT START WITH 100 INCREMENT BY 5;
            CREATE TABLE dbo.AuditEvents (Note VARCHAR(50), Nest INT, UpdatedMask VARBINARY(4));
            CREATE TABLE dbo.Items (Id INT PRIMARY KEY, Status VARCHAR(20), Qty INT);",
            "CREATE TRIGGER dbo.trItemsAfterUpdate ON dbo.Items AFTER UPDATE AS
            BEGIN
                SET NOCOUNT ON;
                IF UPDATE(Status)
                    INSERT INTO dbo.AuditEvents VALUES ('status_changed', TRIGGER_NESTLEVEL(), COLUMNS_UPDATED());
                ELSE
                    INSERT INTO dbo.AuditEvents VALUES ('other_changed', TRIGGER_NESTLEVEL(), COLUMNS_UPDATED());
            END;",
            "CREATE PROCEDURE dbo.usp_SumList @list dbo.IntList READONLY, @total INT OUTPUT AS
            BEGIN
                SELECT @total = SUM(Val) FROM @list;
            END;",
            "CREATE FUNCTION dbo.ufn_Double(@x INT) RETURNS INT AS
            BEGIN
                RETURN @x * 2;
            END;",
        ],
        steps: &[
            DiffStep::ExecOk {
                label: "trigger_update_and_columns_updated",
                sql: "INSERT INTO dbo.Items VALUES (1, 'NEW', 10);
                      UPDATE dbo.Items SET Status = 'PAID' WHERE Id = 1;
                      UPDATE dbo.Items SET Qty = 20 WHERE Id = 1;",
            },
            DiffStep::Query {
                label: "verify_trigger_audit_log",
                sql: "SELECT Note, Nest, UpdatedMask FROM dbo.AuditEvents ORDER BY Note;",
                ordered: true,
            },
            DiffStep::Query {
                label: "tvp_output_and_scalar_udf_and_sequence",
                sql: "DECLARE @t dbo.IntList;
                      INSERT INTO @t VALUES (10), (20), (30);
                      DECLARE @sum INT;
                      EXEC dbo.usp_SumList @list = @t, @total = @sum OUTPUT;
                      DECLARE @s1 INT = NEXT VALUE FOR dbo.SeqOrder;
                      DECLARE @s2 INT = NEXT VALUE FOR dbo.SeqOrder;
                      SELECT @sum AS TvpSum, dbo.ufn_Double(21) AS Doubled, @s1 AS S1, @s2 AS S2;",
                ordered: true,
            },
            DiffStep::Query {
                label: "xact_abort_doomed_tx_in_try_catch",
                sql: "SET XACT_ABORT ON;
                      DECLARE @xs INT = 0;
                      BEGIN TRY
                          BEGIN TRAN;
                          INSERT INTO dbo.Items VALUES (1, 'DUP', 1);
                          COMMIT TRAN;
                      END TRY
                      BEGIN CATCH
                          SET @xs = XACT_STATE();
                          IF XACT_STATE() <> 0 ROLLBACK TRAN;
                      END CATCH;
                      SET XACT_ABORT OFF;
                      SELECT @xs AS DoomedXactState, @@TRANCOUNT AS FinalTranCount;",
                ordered: true,
            },
            DiffStep::Query {
                label: "table_var_rollback_immunity",
                sql: "DECLARE @tv TABLE (Id INT);
                      BEGIN TRAN;
                      INSERT INTO @tv VALUES (42);
                      ROLLBACK TRAN;
                      SELECT Id FROM @tv;",
                ordered: true,
            },
        ],
    }
}

fn temporal_tables() -> DiffSuite {
    DiffSuite {
        name: "temporal_tables",
        category: "System-Versioned Temporal Tables",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.Contracts (
                ContractId INT PRIMARY KEY,
                Rate INT NOT NULL,
                ValidFrom DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                ValidTo DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                PERIOD FOR SYSTEM_TIME (ValidFrom, ValidTo)
            ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.ContractsHistory));",
        ],
        steps: &[
            DiffStep::ExecOk {
                label: "insert_temporal",
                sql: "INSERT INTO dbo.Contracts (ContractId, Rate) VALUES (1, 100);",
            },
            DiffStep::ExecOk {
                label: "update_temporal",
                sql: "WAITFOR DELAY '00:00:00.020'; UPDATE dbo.Contracts SET Rate = 125 WHERE ContractId = 1;",
            },
            DiffStep::ExecOk {
                label: "delete_temporal",
                sql: "WAITFOR DELAY '00:00:00.020'; DELETE FROM dbo.Contracts WHERE ContractId = 1;",
            },
            DiffStep::Query {
                label: "for_system_time_all_returns_both_versions",
                sql: "SELECT ContractId, Rate FROM dbo.Contracts FOR SYSTEM_TIME ALL ORDER BY Rate;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_periods_exposed",
                sql: "SELECT name, start_column_id, end_column_id FROM sys.periods;",
                ordered: true,
            },
        ],
    }
}

fn security_and_permissions() -> DiffSuite {
    DiffSuite {
        name: "security_and_permissions",
        category: "Security, Roles & EXECUTE AS",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.Vault (Id INT PRIMARY KEY, Secret VARCHAR(20));
            INSERT INTO dbo.Vault VALUES (1, 'alpha');
            CREATE USER app_reader WITHOUT LOGIN;
            CREATE USER app_blocked WITHOUT LOGIN;
            CREATE ROLE r_read;
            ALTER ROLE r_read ADD MEMBER app_reader;
            ALTER ROLE r_read ADD MEMBER app_blocked;
            GRANT SELECT ON dbo.Vault TO r_read;
            DENY SELECT ON dbo.Vault TO app_blocked;",
        ],
        steps: &[
            DiffStep::Query {
                label: "execute_as_reader_allowed_select",
                sql: "EXECUTE AS USER = 'app_reader';
                      DECLARE @u NVARCHAR(128) = USER_NAME();
                      DECLARE @s VARCHAR(20);
                      SELECT @s = Secret FROM dbo.Vault WHERE Id = 1;
                      REVERT;
                      SELECT @u, @s, USER_NAME();",
                ordered: true,
            },
            DiffStep::ExpectErrCode {
                label: "execute_as_reader_denied_insert",
                sql: "EXECUTE AS USER = 'app_reader';
                      INSERT INTO dbo.Vault VALUES (2, 'nope');",
                expected_code: Some(229),
            },
            DiffStep::ExecOk {
                label: "revert_after_error_if_needed",
                sql: "REVERT;",
            },
            DiffStep::ExpectErrCode {
                label: "execute_as_blocked_deny_overrides_role_grant",
                sql: "EXECUTE AS USER = 'app_blocked';
                      SELECT Secret FROM dbo.Vault;",
                expected_code: Some(229),
            },
            DiffStep::ExecOk {
                label: "revert_blocked",
                sql: "REVERT;",
            },
            DiffStep::ExpectErrCode {
                label: "execute_as_nonexistent_principal",
                sql: "EXECUTE AS USER = 'no_such_principal_xyz';",
                expected_code: Some(15517),
            },
        ],
    }
}

fn xml_and_openxml() -> DiffSuite {
    DiffSuite {
        name: "xml_and_openxml",
        category: "XML & Legacy OPENXML",
        min_sql_version: 15,
        setup_batches: &[],
        steps: &[
            DiffStep::Query {
                label: "openxml_attr_and_parent_xpath",
                sql: "DECLARE @hdoc INT;
                      DECLARE @xml NVARCHAR(MAX) = N'<ROOT><Cust Id=\"C1\" Name=\"Alice\"><Ord No=\"101\" Amt=\"50\"/><Ord No=\"102\" Amt=\"75\"/></Cust><Cust Id=\"C2\" Name=\"Bob\"><Ord No=\"201\" Amt=\"99\"/></Cust></ROOT>';
                      EXEC sp_xml_preparedocument @hdoc OUTPUT, @xml;
                      SELECT CustId, Name, OrdNo, Amt
                      FROM OPENXML(@hdoc, '/ROOT/Cust/Ord', 1)
                      WITH (
                          CustId VARCHAR(10) '../@Id',
                          Name VARCHAR(20) '../@Name',
                          OrdNo INT '@No',
                          Amt INT '@Amt'
                      )
                      ORDER BY OrdNo;",
                ordered: true,
            },
            DiffStep::Query {
                label: "openxml_element_centric",
                sql: "DECLARE @h INT;
                      EXEC sp_xml_preparedocument @h OUTPUT, N'<Items><Item><Code>A1</Code><Qty>4</Qty></Item><Item><Code>B2</Code><Qty>9</Qty></Item></Items>';
                      SELECT Code, Qty FROM OPENXML(@h, '/Items/Item', 2) WITH (Code VARCHAR(10), Qty INT) ORDER BY Code;",
                ordered: true,
            },
        ],
    }
}

fn catalog_and_metadata_parity() -> DiffSuite {
    DiffSuite {
        name: "catalog_and_metadata_parity",
        category: "Catalog & System Metadata",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.OrdersMeta (
                Id INT PRIMARY KEY,
                Code VARCHAR(20) NULL,
                Amount INT NOT NULL,
                CONSTRAINT CK_OrdersMeta_Amt CHECK (Amount >= 0)
            );
            CREATE UNIQUE INDEX IX_OrdersMeta_Code ON dbo.OrdersMeta (Code) WHERE Code IS NOT NULL;",
            "CREATE VIEW dbo.vOrdersMeta AS SELECT Id, Code FROM dbo.OrdersMeta;",
            "EXEC sp_addextendedproperty @name = N'MS_Description', @value = N'Order table', @level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'OrdersMeta';",
        ],
        steps: &[
            DiffStep::Query {
                label: "sys_indexes_has_filter",
                sql: "SELECT name, is_unique, has_filter FROM sys.indexes WHERE name = 'IX_OrdersMeta_Code';",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_check_constraints_disabled_and_trusted",
                sql: "ALTER TABLE dbo.OrdersMeta NOCHECK CONSTRAINT CK_OrdersMeta_Amt;
                      SELECT name, is_disabled, is_not_trusted FROM sys.check_constraints WHERE name = 'CK_OrdersMeta_Amt';",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_extended_properties",
                sql: "SELECT name, CAST(value AS NVARCHAR(100)) FROM sys.extended_properties WHERE name = 'MS_Description';",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_sql_expression_dependencies_view",
                sql: "SELECT DISTINCT referenced_schema_name = COALESCE(referenced_schema_name, 'dbo'), referenced_entity_name
                      FROM sys.sql_expression_dependencies
                      WHERE referencing_id = OBJECT_ID('dbo.vOrdersMeta');",
                ordered: true,
            },
            DiffStep::Query {
                label: "version_microsoftversion_matches_serverproperty",
                sql: "SELECT CASE WHEN @@MICROSOFTVERSION =
                        (CAST(SERVERPROPERTY('ProductMajorVersion') AS INT) * 16777216)
                        + (CAST(SERVERPROPERTY('ProductMinorVersion') AS INT) * 65536)
                        + CAST(SERVERPROPERTY('ProductBuild') AS INT)
                      THEN 1 ELSE 0 END;",
                ordered: true,
            },
            DiffStep::Query {
                label: "version_resource_version_format",
                sql: "SELECT CASE WHEN CAST(SERVERPROPERTY('ResourceVersion') AS NVARCHAR(32)) =
                        CONCAT(
                            CAST(SERVERPROPERTY('ProductMajorVersion') AS NVARCHAR(8)),
                            N'.',
                            RIGHT(N'00' + CAST(SERVERPROPERTY('ProductMinorVersion') AS NVARCHAR(8)), 2),
                            N'.',
                            RIGHT(N'0000' + CAST(SERVERPROPERTY('ProductBuild') AS NVARCHAR(8)), 4)
                        )
                      THEN 1 ELSE 0 END;",
                ordered: true,
            },
            DiffStep::Query {
                label: "version_system_db_recovery_models",
                sql: "SELECT
                        CAST(DATABASEPROPERTYEX('master', 'Recovery') AS NVARCHAR(16)),
                        CAST(DATABASEPROPERTYEX('tempdb', 'Recovery') AS NVARCHAR(16)),
                        CAST(DATABASEPROPERTYEX('model', 'Recovery') AS NVARCHAR(16)),
                        CAST(DATABASEPROPERTYEX('msdb', 'Recovery') AS NVARCHAR(16));",
                ordered: true,
            },
            DiffStep::Query {
                label: "version_db_compat_and_internal_version_consistency",
                sql: "SELECT
                        CASE WHEN d.compatibility_level = s.cmptlevel
                              AND d.compatibility_level = CAST(DATABASEPROPERTYEX('master', 'CompatibilityLevel') AS INT)
                        THEN 1 ELSE 0 END,
                        CASE WHEN s.version = CAST(DATABASEPROPERTYEX('master', 'Version') AS INT)
                              AND s.version >= 904
                        THEN 1 ELSE 0 END
                      FROM sys.databases d
                      JOIN sys.sysdatabases s ON s.dbid = d.database_id
                      WHERE d.name = 'master';",
                ordered: true,
            },
        ],
    }
}

fn enterprise_result_sets_schemabinding_ddl_triggers_applock_collation() -> DiffSuite {
    DiffSuite {
        name: "enterprise_result_sets_schemabinding_ddl_triggers_applock_collation",
        category: "Result Sets, Schemabinding, DDL Triggers, AppLock & Collation",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.BoundBase (Id INT PRIMARY KEY, Amount INT NOT NULL, ExtraNote NVARCHAR(50) NULL);
             CREATE TABLE dbo.DdlLog (EvType NVARCHAR(100), SchName NVARCHAR(128), ObjName NVARCHAR(128), ObjType NVARCHAR(100));
             CREATE TABLE dbo.AccentWords (Id INT PRIMARY KEY, Word NVARCHAR(40) NOT NULL);
             INSERT INTO dbo.AccentWords VALUES (1, N'cafe'), (2, N'café'), (3, N'CAFÉ'), (4, N'résumé'), (5, N'resume');",
            "CREATE VIEW dbo.vBoundBase WITH SCHEMABINDING AS
             SELECT Id, Amount FROM dbo.BoundBase;",
            "CREATE PROCEDURE dbo.usp_ReshapeSample AS
             BEGIN
                 SELECT 42 AS raw_a, N'abcdef' AS raw_b;
             END;",
            "CREATE PROCEDURE dbo.usp_EmptySample AS
             BEGIN
                 DECLARE @x INT = 1;
             END;",
            "CREATE TRIGGER tr_LogTableDdl ON DATABASE
             FOR DDL_TABLE_EVENTS
             AS
             BEGIN
                 SET NOCOUNT ON;
                 INSERT INTO dbo.DdlLog (EvType, SchName, ObjName, ObjType)
                 VALUES (
                     EVENTDATA().value('(/EVENT_INSTANCE/EventType)[1]', 'NVARCHAR(100)'),
                     EVENTDATA().value('(/EVENT_INSTANCE/SchemaName)[1]', 'NVARCHAR(128)'),
                     EVENTDATA().value('(/EVENT_INSTANCE/ObjectName)[1]', 'NVARCHAR(128)'),
                     EVENTDATA().value('(/EVENT_INSTANCE/ObjectType)[1]', 'NVARCHAR(100)')
                 );
             END;",
        ],
        steps: &[
            DiffStep::Query {
                label: "exec_with_result_sets_reshape",
                sql: "EXEC dbo.usp_ReshapeSample WITH RESULT SETS ((ItemId BIGINT NOT NULL, Tag NVARCHAR(3)));",
                ordered: true,
            },
            DiffStep::ExecOk {
                label: "exec_with_result_sets_none_ok",
                sql: "EXEC dbo.usp_EmptySample WITH RESULT SETS NONE;",
            },
            DiffStep::ExpectErr {
                label: "exec_with_result_sets_none_rejects_rows",
                sql: "EXEC dbo.usp_ReshapeSample WITH RESULT SETS NONE;",
            },
            DiffStep::ExpectErr {
                label: "exec_with_result_sets_column_count_mismatch",
                sql: "EXEC dbo.usp_ReshapeSample WITH RESULT SETS ((OnlyOne INT));",
            },
            DiffStep::ExpectErr {
                label: "schemabinding_blocks_drop_table",
                sql: "DROP TABLE dbo.BoundBase;",
            },
            DiffStep::ExpectErr {
                label: "schemabinding_blocks_drop_referenced_column",
                sql: "ALTER TABLE dbo.BoundBase DROP COLUMN Amount;",
            },
            DiffStep::ExecOk {
                label: "schemabinding_allows_drop_unreferenced_column",
                sql: "ALTER TABLE dbo.BoundBase DROP COLUMN ExtraNote;",
            },
            DiffStep::Query {
                label: "sys_sql_modules_is_schema_bound",
                sql: "SELECT is_schema_bound FROM sys.sql_modules WHERE object_id = OBJECT_ID('dbo.vBoundBase');",
                ordered: true,
            },
            DiffStep::Query {
                label: "ddl_trigger_eventdata_log",
                sql: "CREATE TABLE dbo.DdlProbe (K INT);
                      ALTER TABLE dbo.DdlProbe ADD V INT;
                      DROP TABLE dbo.DdlProbe;
                      SELECT EvType, SchName, ObjName, ObjType FROM dbo.DdlLog ORDER BY EvType, ObjName;",
                ordered: true,
            },
            DiffStep::ExpectErr {
                label: "applock_test_transaction_outside_tx_errors",
                sql: "SELECT APPLOCK_TEST('public', 'diff_lock', 'Shared', 'Transaction');",
            },
            DiffStep::Query {
                label: "applock_mode_and_test_lifecycle",
                sql: "DECLARE @rc1 INT, @rc2 INT;
                      DECLARE @m0 NVARCHAR(32) = APPLOCK_MODE('public', 'diff_lock', 'Session');
                      EXEC @rc1 = sp_getapplock @Resource = 'diff_lock', @LockMode = 'Shared', @LockOwner = 'Session';
                      DECLARE @m1 NVARCHAR(32) = APPLOCK_MODE('public', 'diff_lock', 'Session');
                      DECLARE @t_same SMALLINT = APPLOCK_TEST('public', 'diff_lock', 'Exclusive', 'Session');
                      DECLARE @t_other_s SMALLINT, @t_other_x SMALLINT;
                      BEGIN TRANSACTION;
                          SET @t_other_s = APPLOCK_TEST('public', 'diff_lock', 'Shared', 'Transaction');
                          SET @t_other_x = APPLOCK_TEST('public', 'diff_lock', 'Exclusive', 'Transaction');
                      COMMIT TRANSACTION;
                      EXEC @rc2 = sp_releaseapplock @Resource = 'diff_lock', @LockOwner = 'Session';
                      DECLARE @m2 NVARCHAR(32) = APPLOCK_MODE('public', 'diff_lock', 'Session');
                      SELECT @rc1, @rc2, @m0, @m1, @t_same, @t_other_s, @t_other_x, @m2;",
                ordered: true,
            },
            DiffStep::Query {
                label: "collate_accent_sensitivity_ai_vs_as",
                sql: "SELECT
                        CASE WHEN N'cafe' COLLATE Latin1_General_CI_AI = N'café' THEN 1 ELSE 0 END,
                        CASE WHEN N'cafe' COLLATE Latin1_General_CI_AS = N'café' THEN 1 ELSE 0 END,
                        CASE WHEN N'Cafe' COLLATE Latin1_General_CS_AI = N'Café' THEN 1 ELSE 0 END,
                        CASE WHEN N'cafe' COLLATE Latin1_General_CS_AI = N'Café' THEN 1 ELSE 0 END,
                        (SELECT COUNT(*) FROM dbo.AccentWords WHERE Word COLLATE Latin1_General_CI_AI LIKE N'resume'),
                        (SELECT COUNT(*) FROM dbo.AccentWords WHERE Word COLLATE Latin1_General_CI_AS LIKE N'resume'),
                        (SELECT COUNT(*) FROM (SELECT Word COLLATE Latin1_General_CI_AI AS W FROM dbo.AccentWords GROUP BY Word COLLATE Latin1_General_CI_AI) g1),
                        (SELECT COUNT(*) FROM (SELECT Word COLLATE Latin1_General_CI_AS AS W FROM dbo.AccentWords GROUP BY Word COLLATE Latin1_General_CI_AS) g2);",
                ordered: true,
            },
            DiffStep::Query {
                label: "approx_aggregates_sql2022",
                sql: "SELECT
                        APPROX_COUNT_DISTINCT(v),
                        APPROX_PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY v),
                        APPROX_PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY v)
                      FROM (VALUES (10), (20), (30), (40), (20), (NULL)) AS t(v);",
                ordered: true,
            },
            DiffStep::Query {
                label: "filegroup_and_file_metadata",
                sql: "SELECT
                        FILEGROUP_ID('PRIMARY'),
                        FILEGROUP_NAME(1),
                        FILEGROUPPROPERTY('PRIMARY', 'IsDefault'),
                        FILEGROUPPROPERTY('PRIMARY', 'IsUserDefinedFG'),
                        FILEGROUPPROPERTY('PRIMARY', 'IsReadOnly'),
                        FILE_ID(FILE_NAME(1)),
                        FILEPROPERTY(FILE_NAME(1), 'IsPrimaryFile'),
                        FILEPROPERTY(FILE_NAME(1), 'IsLogFile'),
                        FILEPROPERTY(FILE_NAME(2), 'IsLogFile');",
                ordered: true,
            },
            DiffStep::Query {
                label: "crypt_gen_random_and_passphrase_roundtrip",
                sql: "DECLARE @r VARBINARY(16) = CRYPT_GEN_RANDOM(16);
                      DECLARE @c1 VARBINARY(8000) = ENCRYPTBYPASSPHRASE('test_pass', 'hello_crypto');
                      DECLARE @c2 VARBINARY(8000) = ENCRYPTBYPASSPHRASE('test_pass', 'bound_payload', 1, 'ctx1');
                      SELECT
                        DATALENGTH(@r),
                        CAST(DECRYPTBYPASSPHRASE('test_pass', @c1) AS VARCHAR(50)),
                        DECRYPTBYPASSPHRASE('wrong_pass', @c1),
                        CAST(DECRYPTBYPASSPHRASE('test_pass', @c2, 1, 'ctx1') AS VARCHAR(50)),
                        DECRYPTBYPASSPHRASE('test_pass', @c2, 1, 'ctx2');",
                ordered: true,
            },
        ],
    }
}

fn security_governance_and_query_fidelity() -> DiffSuite {
    DiffSuite {
        name: "security_governance_and_query_fidelity",
        category: "RLS, Masking, Updatable Views, Nested XML & MAXRECURSION",
        min_sql_version: 16,
        setup_batches: &[
            "CREATE TABLE dbo.AlterBackfill (
                Id INT PRIMARY KEY,
                Label NVARCHAR(40) NOT NULL
             );
             INSERT INTO dbo.AlterBackfill VALUES (1, N'One'), (2, N'Two');",
            "CREATE TABLE dbo.XmlGroups (GrpId INT PRIMARY KEY, GrpName NVARCHAR(40));
             CREATE TABLE dbo.XmlItems (ItemId INT PRIMARY KEY, GrpId INT, ItemName NVARCHAR(40));
             INSERT INTO dbo.XmlGroups VALUES (1, N'A&B'), (2, N'Clean');
             INSERT INTO dbo.XmlItems VALUES (10, 1, N'X < Y'), (11, 1, N'P & Q'), (20, 2, N'Solo');",
            "CREATE TABLE dbo.UpdBase (
                Id INT PRIMARY KEY,
                Category NVARCHAR(20) NOT NULL,
                Qty INT NOT NULL
             );
             INSERT INTO dbo.UpdBase VALUES (1, N'Books', 10), (2, N'Tools', 20);",
            "CREATE VIEW dbo.vBooksOnly AS
             SELECT Id, Category AS Cat, Qty FROM dbo.UpdBase WHERE Category = N'Books'
             WITH CHECK OPTION;",
            "CREATE TABLE dbo.MaskedLedger (
                Id INT PRIMARY KEY,
                Email VARCHAR(100) MASKED WITH (FUNCTION = 'email()') NULL,
                Code VARCHAR(20) MASKED WITH (FUNCTION = 'partial(2, \"XXX\", 2)') NULL,
                Amount INT MASKED WITH (FUNCTION = 'default()') NOT NULL,
                EventDate DATE MASKED WITH (FUNCTION = 'datetime(\"Y\")') NULL
             );
             INSERT INTO dbo.MaskedLedger VALUES
                (1, 'bob@example.com', 'AB1234CD', 4200, '2024-05-19'),
                (2, NULL, 'XY', 100, NULL);
             CREATE USER diff_mask_user WITHOUT LOGIN;
             GRANT SELECT ON dbo.MaskedLedger TO diff_mask_user;",
            "CREATE TABLE dbo.RlsOrders (
                OrderId INT PRIMARY KEY,
                TenantId INT NOT NULL,
                Note NVARCHAR(40) NOT NULL
             );
             INSERT INTO dbo.RlsOrders VALUES
                (1, 100, N'T100-1'),
                (2, 100, N'T100-2'),
                (3, 200, N'T200-1');",
            "CREATE FUNCTION dbo.fn_diff_rls(@TenantId INT)
             RETURNS TABLE
             WITH SCHEMABINDING
             AS
             RETURN SELECT 1 AS allow_row
                    WHERE @TenantId = CAST(SESSION_CONTEXT(N'DiffTenant') AS INT)
                       OR CAST(SESSION_CONTEXT(N'DiffBypass') AS INT) = 1;",
            "CREATE SECURITY POLICY dbo.DiffTenantPolicy
                ADD FILTER PREDICATE dbo.fn_diff_rls(TenantId) ON dbo.RlsOrders,
                ADD BLOCK PREDICATE dbo.fn_diff_rls(TenantId) ON dbo.RlsOrders AFTER INSERT,
                ADD BLOCK PREDICATE dbo.fn_diff_rls(TenantId) ON dbo.RlsOrders AFTER UPDATE
             WITH (STATE = ON);",
        ],
        steps: &[
            DiffStep::Query {
                label: "option_maxrecursion_explicit_default_zero_and_error_530",
                sql: "DECLARE @ok_cnt INT, @err_explicit INT = 0, @err_default INT = 0, @zero_cnt INT;
                      WITH c1 AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM c1 WHERE n < 4)
                      SELECT @ok_cnt = COUNT(*) FROM c1 OPTION (MAXRECURSION 3);
                      BEGIN TRY
                          WITH c2 AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM c2 WHERE n < 5)
                          SELECT COUNT(*) FROM c2 OPTION (MAXRECURSION 3);
                      END TRY
                      BEGIN CATCH
                          SET @err_explicit = ERROR_NUMBER();
                      END CATCH
                      BEGIN TRY
                          WITH c3 AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM c3 WHERE n <= 101)
                          SELECT COUNT(*) FROM c3;
                      END TRY
                      BEGIN CATCH
                          SET @err_default = ERROR_NUMBER();
                      END CATCH;
                      WITH c4 AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM c4 WHERE n < 120)
                      SELECT @zero_cnt = COUNT(*) FROM c4 OPTION (MAXRECURSION 0);
                      SELECT @ok_cnt, @err_explicit, @err_default, @zero_cnt;",
                ordered: true,
            },
            DiffStep::ExecOk {
                label: "alter_table_add_col_setup",
                sql: "ALTER TABLE dbo.AlterBackfill ADD NullDef INT NULL DEFAULT 7;
                      ALTER TABLE dbo.AlterBackfill ADD WithVals INT NULL DEFAULT 9 WITH VALUES;
                      ALTER TABLE dbo.AlterBackfill ADD NotNullDef NVARCHAR(10) NOT NULL DEFAULT N'ok';
                      INSERT INTO dbo.AlterBackfill (Id, Label) VALUES (3, N'Three');",
            },
            DiffStep::Query {
                label: "alter_table_add_col_default_not_null_and_with_values",
                sql: "DECLARE @err4901 INT = 0;
                      BEGIN TRY
                          ALTER TABLE dbo.AlterBackfill ADD BadNN INT NOT NULL;
                      END TRY
                      BEGIN CATCH
                          SET @err4901 = ERROR_NUMBER();
                      END CATCH
                      SELECT Id, NullDef, WithVals, NotNullDef, @err4901 AS Err4901
                      FROM dbo.AlterBackfill ORDER BY Id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "nested_for_xml_type_composition_and_value",
                sql: "SELECT
                        (SELECT
                            g.GrpId AS '@id',
                            g.GrpName AS 'name',
                            (SELECT i.ItemName AS 'it'
                             FROM dbo.XmlItems i
                             WHERE i.GrpId = g.GrpId
                             ORDER BY i.ItemId
                             FOR XML PATH(''), TYPE) AS 'items'
                         FROM dbo.XmlGroups g
                         ORDER BY g.GrpId
                         FOR XML PATH('grp'), ROOT('all')),
                        STUFF((SELECT N', ' + ItemName
                               FROM dbo.XmlItems
                               ORDER BY ItemId
                               FOR XML PATH(''), TYPE).value('.', 'NVARCHAR(MAX)'), 1, 2, N''),
                        STUFF((SELECT CHAR(13) + CHAR(10) + ItemName
                               FROM dbo.XmlItems
                               WHERE ItemId IN (10, 20)
                               ORDER BY ItemId
                               FOR XML PATH(''), TYPE).value('.', 'NVARCHAR(MAX)'), 1, 2, N'');",
                ordered: true,
            },
            DiffStep::Query {
                label: "updatable_views_and_with_check_option_error_550",
                sql: "INSERT INTO dbo.vBooksOnly (Id, Cat, Qty) VALUES (3, N'Books', 30);
                      DECLARE @ins_err INT = 0, @upd_err INT = 0;
                      BEGIN TRY
                          INSERT INTO dbo.vBooksOnly (Id, Cat, Qty) VALUES (4, N'Tools', 40);
                      END TRY
                      BEGIN CATCH
                          SET @ins_err = ERROR_NUMBER();
                      END CATCH
                      UPDATE dbo.vBooksOnly SET Qty = Qty + 5;
                      BEGIN TRY
                          UPDATE dbo.vBooksOnly SET Cat = N'Other' WHERE Id = 1;
                      END TRY
                      BEGIN CATCH
                          SET @upd_err = ERROR_NUMBER();
                      END CATCH
                      DELETE FROM dbo.vBooksOnly WHERE Id IN (2, 3);
                      SELECT Id, Category, Qty, @ins_err AS InsErr, @upd_err AS UpdErr
                      FROM dbo.UpdBase ORDER BY Id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "dynamic_data_masking_and_unmask_permissions",
                sql: "DECLARE @m_email VARCHAR(100), @m_code VARCHAR(20), @m_amt INT, @m_dt DATE, @m_null_email VARCHAR(100), @m_short_code VARCHAR(20);
                      DECLARE @u_email VARCHAR(100), @u_amt INT;
                      EXECUTE AS USER = 'diff_mask_user';
                      SELECT @m_email = Email, @m_code = Code, @m_amt = Amount, @m_dt = EventDate
                      FROM dbo.MaskedLedger WHERE Email = 'bob@example.com';
                      SELECT @m_null_email = Email, @m_short_code = Code
                      FROM dbo.MaskedLedger WHERE Id = 2;
                      REVERT;
                      GRANT UNMASK TO diff_mask_user;
                      EXECUTE AS USER = 'diff_mask_user';
                      SELECT @u_email = Email, @u_amt = Amount FROM dbo.MaskedLedger WHERE Id = 1;
                      REVERT;
                      REVOKE UNMASK FROM diff_mask_user;
                      SELECT @m_email, @m_code, @m_amt, @m_dt, @m_null_email, @m_short_code, @u_email, @u_amt,
                             (SELECT COUNT(*) FROM sys.masked_columns WHERE object_id = OBJECT_ID('dbo.MaskedLedger') AND is_masked = 1);",
                ordered: true,
            },
            DiffStep::Query {
                label: "row_level_security_filter_and_block_predicates",
                sql: "EXEC sp_set_session_context @key = N'DiffTenant', @value = 100;
                      EXEC sp_set_session_context @key = N'DiffBypass', @value = 0;
                      DECLARE @t100_cnt INT = (SELECT COUNT(*) FROM dbo.RlsOrders);
                      INSERT INTO dbo.RlsOrders VALUES (4, 100, N'T100-3');
                      DECLARE @blk_ins INT = 0, @blk_upd INT = 0;
                      BEGIN TRY
                          INSERT INTO dbo.RlsOrders VALUES (5, 200, N'Forbidden');
                      END TRY
                      BEGIN CATCH
                          SET @blk_ins = ERROR_NUMBER();
                      END CATCH
                      BEGIN TRY
                          UPDATE dbo.RlsOrders SET TenantId = 200 WHERE OrderId = 1;
                      END TRY
                      BEGIN CATCH
                          SET @blk_upd = ERROR_NUMBER();
                      END CATCH
                      DELETE FROM dbo.RlsOrders WHERE OrderId IN (2, 3);
                      ALTER SECURITY POLICY dbo.DiffTenantPolicy WITH (STATE = OFF);
                      DECLARE @all_cnt INT = (SELECT COUNT(*) FROM dbo.RlsOrders);
                      DECLARE @pol_cnt INT = (SELECT COUNT(*) FROM sys.security_policies WHERE name = 'DiffTenantPolicy');
                      DECLARE @pred_cnt INT = (SELECT COUNT(*) FROM sys.security_predicates WHERE object_id = OBJECT_ID('dbo.DiffTenantPolicy'));
                      SELECT @t100_cnt, @blk_ins, @blk_upd, @all_cnt, @pol_cnt, @pred_cnt;",
                ordered: true,
            },
            DiffStep::Query {
                label: "residual_hash_join_left_right_full_outer_parity",
                sql: "CREATE TABLE #JL (Id INT, Val INT);
                      CREATE TABLE #JR (Id INT, IsActive BIT, MinVal INT, Name VARCHAR(20));
                      INSERT INTO #JL VALUES (1, 100), (2, 10), (3, 50), (NULL, 99);
                      INSERT INTO #JR VALUES
                          (1, 1, 50, 'r1_ok'),
                          (1, 0, 50, 'r1_off'),
                          (2, 1, 50, 'r2_low'),
                          (4, 1, 10, 'r4_only'),
                          (NULL, 1, 0, 'r9_null');
                      SELECT 'L' AS Side, l.Id, r.Name
                      FROM #JL l
                      LEFT JOIN #JR r ON l.Id = r.Id AND r.IsActive = 1 AND l.Val >= r.MinVal
                      UNION ALL
                      SELECT 'R' AS Side, l.Id, r.Name
                      FROM #JL l
                      RIGHT JOIN #JR r ON l.Id = r.Id AND r.IsActive = 1 AND l.Val >= r.MinVal
                      UNION ALL
                      SELECT 'F' AS Side, l.Id, r.Name
                      FROM #JL l
                      FULL OUTER JOIN #JR r ON l.Id = r.Id AND r.IsActive = 1 AND l.Val >= r.MinVal
                      ORDER BY Side, Id, Name;",
                ordered: true,
            },
            DiffStep::Query {
                label: "set_op_trailing_order_by_offset_fetch_and_join_where_pushdown",
                sql: "SELECT Id AS ItemId, Val AS Score FROM #JL WHERE Id IS NOT NULL
                      UNION ALL
                      SELECT Id, MinVal FROM #JR WHERE Id IS NOT NULL
                      ORDER BY ItemId ASC, Score DESC
                      OFFSET 1 ROWS FETCH NEXT 4 ROWS ONLY;",
                ordered: true,
            },
            DiffStep::Query {
                label: "left_join_anti_join_where_not_pushed_to_right",
                sql: "SELECT l.Id, l.Val
                      FROM #JL l
                      LEFT JOIN #JR r ON l.Id = r.Id AND r.IsActive = 1
                      WHERE r.Id IS NULL AND l.Val >= 50
                      ORDER BY COALESCE(l.Id, 999);",
                ordered: true,
            },
            DiffStep::Query {
                label: "context_info_default_null_nstring_alias_and_checkpoint",
                sql: "DECLARE @init_null BIT = CASE WHEN CONTEXT_INFO() IS NULL THEN 1 ELSE 0 END;
                      SET CONTEXT_INFO 0xCAFE;
                      DECLARE @after_set VARBINARY(2) = SUBSTRING(CONTEXT_INFO(), 1, 2);
                      SET CONTEXT_INFO 0x;
                      DECLARE @after_clear BIT = CASE WHEN CONTEXT_INFO() IS NULL THEN 1 ELSE 0 END;
                      CHECKPOINT;
                      SELECT @init_null AS N'InitNull', @after_set AS N'AfterSet', @after_clear AS N'AfterClear';",
                ordered: true,
            },
            DiffStep::Query {
                label: "multi_table_join_where_pushdown_correlated_exists_and_outer_apply",
                sql: "CREATE TABLE #JM (Id INT, Tag VARCHAR(20), Weight INT);
                      INSERT INTO #JM VALUES (1, 'r1_ok', 10), (2, 'r2_low', 20), (3, 'none', 30);
                      SELECT l.Id, r.Name, m.Weight, ap.TopName
                      FROM #JL l
                      LEFT JOIN #JR r ON l.Id = r.Id AND r.IsActive = 1
                      INNER JOIN #JM m ON m.Id = l.Id
                      OUTER APPLY (
                          SELECT TOP 1 r2.Name AS TopName
                          FROM #JR r2
                          WHERE r2.Id = l.Id
                          ORDER BY r2.Name
                      ) ap
                      WHERE (r.Name = m.Tag OR r.Id IS NULL)
                        AND EXISTS (SELECT 1 FROM #JM m2 WHERE m2.Id = l.Id AND m2.Weight >= 10)
                      ORDER BY l.Id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "catalog_metadata_constraints_permissions_and_config_parity",
                sql: "CREATE TABLE dbo.DiffMetaParent (Id INT PRIMARY KEY);
                      CREATE TABLE dbo.DiffMetaChild (
                          Id INT PRIMARY KEY,
                          ParentId INT NOT NULL,
                          Qty INT NOT NULL,
                          CONSTRAINT CK_DiffMetaChild_Qty CHECK (Qty >= 0),
                          CONSTRAINT FK_DiffMetaChild_Parent FOREIGN KEY (ParentId) REFERENCES dbo.DiffMetaParent(Id)
                      );
                      SELECT
                          (SELECT COUNT(*) FROM sys.check_constraints ck
                           LEFT JOIN sys.filetable_system_defined_objects ft
                             ON ck.parent_object_id = ft.parent_object_id AND ck.object_id = ft.object_id
                           WHERE ck.parent_object_id = OBJECT_ID('dbo.DiffMetaChild')
                             AND ck.is_disabled = 0 AND ck.is_not_trusted = 0
                             AND ck.is_ms_shipped = 0 AND ft.object_id IS NULL) AS CkCnt,
                          (SELECT COUNT(*) FROM sys.foreign_keys fk
                           LEFT JOIN sys.filetable_system_defined_objects ft
                             ON fk.parent_object_id = ft.parent_object_id AND fk.object_id = ft.object_id
                           WHERE fk.parent_object_id = OBJECT_ID('dbo.DiffMetaChild')
                             AND fk.is_disabled = 0 AND fk.is_not_trusted = 0
                             AND fk.is_ms_shipped = 0 AND ft.object_id IS NULL) AS FkCnt,
                          (SELECT CAST(value AS INT) FROM [master].[dbo].[sysconfigures] WHERE config = 1126) AS FullTextLang,
                          (SELECT COUNT(*) FROM [master].[dbo].[sysdatabases] WHERE name = N'master') AS MasterDbCnt,
                          (SELECT COUNT(*) FROM sys.database_scoped_configurations WHERE name = N'MAXDOP') AS MaxDopCfgCnt,
                          (SELECT COUNT(*) FROM sys.server_permissions WHERE state = N'D') AS DeniedSrvPerms,
                          (SELECT CASE WHEN COUNT(*) > 0 THEN 1 ELSE 0 END FROM sys.fn_builtin_permissions('')) AS HasBuiltinPerms;",
                ordered: true,
            },
            DiffStep::Query {
                label: "binary_substring_datalength_and_null_propagation_parity",
                sql: "DECLARE @bin VARBINARY(8) = 0xCAFEBABE;
                      SELECT
                          SUBSTRING(@bin, 1, 2) AS S1,
                          SUBSTRING(@bin, 0, 2) AS S0,
                          SUBSTRING(@bin, 3, 10) AS S3,
                          SUBSTRING(CAST(NULL AS VARBINARY(4)), 1, 2) AS SNull,
                          DATALENGTH(@bin) AS BinLen,
                          DATALENGTH(CAST(NULL AS VARBINARY(4))) AS NullLen,
                          LEFT(CAST(NULL AS VARCHAR(10)), 2) AS LeftNull,
                          RIGHT(CAST(NULL AS VARCHAR(10)), 2) AS RightNull;",
                ordered: true,
            },
            DiffStep::Query {
                label: "inline_column_constraints_fk_check_and_catalog_parity",
                sql: "CREATE TABLE dbo.DiffInlineParent (
                          Id INT NOT NULL CONSTRAINT PK_DiffInlineParent PRIMARY KEY
                      );
                      CREATE TABLE dbo.DiffInlineChild (
                          Id INT NOT NULL CONSTRAINT PK_DiffInlineChild PRIMARY KEY,
                          ParentId INT NOT NULL CONSTRAINT FK_DiffInlineChild_Parent REFERENCES dbo.DiffInlineParent(Id) ON DELETE CASCADE,
                          Qty INT NOT NULL CONSTRAINT CK_DiffInlineChild_Qty CHECK (Qty >= 0),
                          Flag BIT NOT NULL CONSTRAINT DF_DiffInlineChild_Flag DEFAULT (1)
                      );
                      INSERT INTO dbo.DiffInlineParent VALUES (1);
                      INSERT INTO dbo.DiffInlineChild (Id, ParentId, Qty) VALUES (10, 1, 5);
                      DECLARE @chk_err INT = 0, @fk_err INT = 0;
                      BEGIN TRY
                          INSERT INTO dbo.DiffInlineChild (Id, ParentId, Qty) VALUES (11, 1, -1);
                      END TRY
                      BEGIN CATCH SET @chk_err = 1; END CATCH
                      BEGIN TRY
                          INSERT INTO dbo.DiffInlineChild (Id, ParentId, Qty) VALUES (12, 999, 1);
                      END TRY
                      BEGIN CATCH SET @fk_err = 1; END CATCH
                      DELETE FROM dbo.DiffInlineParent WHERE Id = 1;
                      SELECT
                          @chk_err,
                          @fk_err,
                          (SELECT COUNT(*) FROM dbo.DiffInlineChild),
                          (SELECT name FROM sys.check_constraints WHERE parent_object_id = OBJECT_ID('dbo.DiffInlineChild')),
                          (SELECT name FROM sys.foreign_keys WHERE parent_object_id = OBJECT_ID('dbo.DiffInlineChild'));",
                ordered: true,
            },
            DiffStep::Query {
                label: "partition_function_dollar_partition_and_switch_parity",
                sql: "CREATE PARTITION FUNCTION pf_DiffLeft (INT) AS RANGE LEFT FOR VALUES (10, 20);
                      CREATE PARTITION FUNCTION pf_DiffRight (INT) AS RANGE RIGHT FOR VALUES (10, 20);
                      CREATE TABLE dbo.DiffSwitchSrc (Id INT NOT NULL, Val VARCHAR(10));
                      CREATE TABLE dbo.DiffSwitchDst (Id INT NOT NULL, Val VARCHAR(10));
                      INSERT INTO dbo.DiffSwitchSrc VALUES (1, 'a'), (2, 'b');
                      ALTER TABLE dbo.DiffSwitchSrc SWITCH TO dbo.DiffSwitchDst;
                      SELECT
                          $PARTITION.pf_DiffLeft(NULL),
                          $PARTITION.pf_DiffLeft(10),
                          $PARTITION.pf_DiffLeft(11),
                          $PARTITION.pf_DiffRight(9),
                          $PARTITION.pf_DiffRight(10),
                          $PARTITION.pf_DiffRight(20),
                          (SELECT COUNT(*) FROM dbo.DiffSwitchSrc),
                          (SELECT COUNT(*) FROM dbo.DiffSwitchDst);",
                ordered: true,
            },
            DiffStep::Query {
                label: "spatial_geometry_geography_and_hierarchyid_parity",
                sql: "DECLARE @g1 GEOMETRY = geometry::Point(0, 0, 0);
                      DECLARE @g2 GEOMETRY = geometry::STGeomFromText('POINT(3 4)', 0);
                      DECLARE @geo GEOGRAPHY = geography::Point(40.7128, -74.0060, 4326);
                      DECLARE @h HIERARCHYID = hierarchyid::Parse('/1/2/3/');
                      DECLARE @p HIERARCHYID = hierarchyid::Parse('/1/2/');
                      SELECT
                          CAST(@g1.STDistance(@g2) AS INT),
                          CAST(@g2.STX AS INT),
                          CAST(@g2.STY AS INT),
                          @geo.STSrid,
                          @h.GetLevel(),
                          @h.IsDescendantOf(@p),
                          @p.IsDescendantOf(@h),
                          @h.GetAncestor(1).ToString(),
                          @h.GetReparentedValue(@p, hierarchyid::Parse('/9/')).ToString();",
                ordered: true,
            },
            DiffStep::Query {
                label: "always_encrypted_cmk_cek_ddl_and_catalog_parity",
                sql: "CREATE COLUMN MASTER KEY [CMK_DiffTest]
                      WITH (
                          KEY_STORE_PROVIDER_NAME = N'MSSQL_CERTIFICATE_STORE',
                          KEY_PATH = N'CurrentUser/my/AABBCCDDEE00112233445566778899FF'
                      );
                      CREATE COLUMN ENCRYPTION KEY [CEK_DiffTest]
                      WITH VALUES (
                          COLUMN_MASTER_KEY = [CMK_DiffTest],
                          ALGORITHM = 'RSA_OAEP',
                          ENCRYPTED_VALUE = 0x016E00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDDEEFF
                      );
                      DECLARE @cmk_name NVARCHAR(128) = (SELECT name FROM sys.column_master_keys WHERE name = 'CMK_DiffTest');
                      DECLARE @cek_name NVARCHAR(128) = (SELECT name FROM sys.column_encryption_keys WHERE name = 'CEK_DiffTest');
                      DECLARE @alg NVARCHAR(128) = (SELECT encryption_algorithm_name FROM sys.column_encryption_key_values WHERE column_encryption_key_id = (SELECT column_encryption_key_id FROM sys.column_encryption_keys WHERE name = 'CEK_DiffTest'));
                      DROP COLUMN ENCRYPTION KEY [CEK_DiffTest];
                      DROP COLUMN MASTER KEY [CMK_DiffTest];
                      SELECT @cmk_name, @cek_name, @alg, (SELECT COUNT(*) FROM sys.column_master_keys WHERE name = 'CMK_DiffTest');",
                ordered: true,
            },
        ],
    }
}

fn error_number_parity_sql2019() -> DiffSuite {
    DiffSuite {
        name: "error_number_parity_sql2019",
        category: "SQL Server Error Numbers",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.ErrParents (
                ParentId INT PRIMARY KEY,
                Code VARCHAR(5) NOT NULL UNIQUE,
                Tag VARCHAR(20) NULL,
                Amount INT NOT NULL CHECK (Amount >= 0)
            );
            CREATE UNIQUE INDEX UX_ErrParents_Tag ON dbo.ErrParents(Tag) WHERE Tag IS NOT NULL;
            CREATE TABLE dbo.ErrChildren (
                ChildId INT PRIMARY KEY,
                ParentId INT NOT NULL REFERENCES dbo.ErrParents(ParentId)
            );
            INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (1, 'A1', 'T1', 10);
            INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (2, 'A2', 'T2', 20);",
        ],
        steps: &[
            DiffStep::ExpectErrCode {
                label: "pk_violation_2627",
                sql: "INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (1, 'B1', 'T3', 10);",
                expected_code: Some(2627),
            },
            DiffStep::ExpectErrCode {
                label: "unique_constraint_violation_2627",
                sql: "INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (3, 'A1', 'T3', 10);",
                expected_code: Some(2627),
            },
            DiffStep::ExpectErrCode {
                label: "unique_index_violation_2601",
                sql: "INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (4, 'A4', 'T1', 10);",
                expected_code: Some(2601),
            },
            DiffStep::ExpectErrCode {
                label: "fk_violation_547",
                sql: "INSERT INTO dbo.ErrChildren (ChildId, ParentId) VALUES (1, 999);",
                expected_code: Some(547),
            },
            DiffStep::ExpectErrCode {
                label: "check_constraint_violation_547",
                sql: "INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (5, 'A5', 'T5', -1);",
                expected_code: Some(547),
            },
            DiffStep::ExpectErrCode {
                label: "not_null_violation_515",
                sql: "INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (6, NULL, 'T6', 1);",
                expected_code: Some(515),
            },
            DiffStep::ExpectErrCode {
                label: "string_truncation_2628",
                sql: "INSERT INTO dbo.ErrParents (ParentId, Code, Tag, Amount) VALUES (7, 'TOO_LONG_CODE', 'T7', 1);",
                expected_code: Some(2628),
            },
            DiffStep::ExpectErrCode {
                label: "invalid_object_208",
                sql: "SELECT * FROM dbo.NoSuchTable_ErrTest;",
                expected_code: Some(208),
            },
            DiffStep::ExpectErrCode {
                label: "invalid_column_207",
                sql: "SELECT NoSuchCol FROM dbo.ErrParents;",
                expected_code: Some(207),
            },
            DiffStep::ExpectErrCode {
                label: "divide_by_zero_8134",
                sql: "SELECT 1 / 0;",
                expected_code: Some(8134),
            },
            DiffStep::ExpectErrCode {
                label: "conversion_failed_245",
                sql: "SELECT CAST('not_an_int' AS INT);",
                expected_code: Some(245),
            },
            DiffStep::ExpectErrCode {
                label: "duplicate_object_2714",
                sql: "CREATE TABLE dbo.ErrParents (Id INT);",
                expected_code: Some(2714),
            },
            DiffStep::Query {
                label: "catch_error_number_2601_and_2627_and_2628",
                sql: "DECLARE @e1 INT = 0, @e2 INT = 0, @e3 INT = 0;
                      BEGIN TRY INSERT INTO dbo.ErrParents VALUES (1, 'Z1', 'Z1', 1); END TRY BEGIN CATCH SET @e1 = ERROR_NUMBER(); END CATCH;
                      BEGIN TRY INSERT INTO dbo.ErrParents VALUES (9, 'Z2', 'T1', 1); END TRY BEGIN CATCH SET @e2 = ERROR_NUMBER(); END CATCH;
                      BEGIN TRY INSERT INTO dbo.ErrParents VALUES (10, '123456', 'Z3', 1); END TRY BEGIN CATCH SET @e3 = ERROR_NUMBER(); END CATCH;
                      SELECT @e1 AS PkErr, @e2 AS UniqueIdxErr, @e3 AS TruncErr;",
                ordered: true,
            },
        ],
    }
}

fn sp_msforeachtable_test_reset_parity() -> DiffSuite {
    DiffSuite {
        name: "sp_msforeachtable_test_reset_parity",
        category: "Test Reset & Lifecycle",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.ResetParents (
                Id INT PRIMARY KEY,
                Name NVARCHAR(50) NOT NULL
            );
            CREATE TABLE dbo.ResetChildren (
                Id INT PRIMARY KEY,
                ParentId INT NOT NULL REFERENCES dbo.ResetParents(Id)
            );
            CREATE TABLE dbo.SeedLookup (
                Code VARCHAR(10) PRIMARY KEY
            );
            INSERT INTO dbo.ResetParents VALUES (1, N'Alpha'), (2, N'Beta');
            INSERT INTO dbo.ResetChildren VALUES (10, 1), (20, 2);
            INSERT INTO dbo.SeedLookup VALUES ('KEEP');",
        ],
        steps: &[
            DiffStep::ExecOk {
                label: "msforeachtable_disable_constraints_delete_non_seed_reenable",
                sql: "EXEC sp_MSforeachtable 'ALTER TABLE ? NOCHECK CONSTRAINT ALL';
                      EXEC sp_MSforeachtable @command1 = 'DELETE FROM ?', @whereand = 'AND o.name <> ''SeedLookup''';
                      EXEC sp_MSforeachtable 'ALTER TABLE ? WITH CHECK CHECK CONSTRAINT ALL';",
            },
            DiffStep::Query {
                label: "msforeachtable_verify_counts_after_reset",
                sql: "SELECT
                        (SELECT COUNT(*) FROM dbo.ResetParents) AS Parents,
                        (SELECT COUNT(*) FROM dbo.ResetChildren) AS Children,
                        (SELECT COUNT(*) FROM dbo.SeedLookup) AS Seed;",
                ordered: true,
            },
            DiffStep::ExecOk {
                label: "msforeachtable_custom_replacechar_and_pre_post",
                sql: "CREATE TABLE dbo.AuditLog (Msg NVARCHAR(50));
                      EXEC sp_MSforeachtable
                          @command1 = 'INSERT INTO dbo.AuditLog VALUES (''#'')',
                          @replacechar = '#',
                          @whereand = 'AND o.name = ''SeedLookup''',
                          @precommand = 'INSERT INTO dbo.AuditLog VALUES (''PRE'')',
                          @postcommand = 'INSERT INTO dbo.AuditLog VALUES (''POST'')';",
            },
            DiffStep::Query {
                label: "msforeachtable_verify_pre_table_post_log",
                sql: "SELECT Msg FROM dbo.AuditLog ORDER BY Msg;",
                ordered: true,
            },
        ],
    }
}

fn table_locking_hints_multi_session_parity() -> MultiSessionDiffSuite {
    MultiSessionDiffSuite {
        name: "table_locking_hints_multi_session_parity",
        category: "Row-Locking Table Hints",
        min_sql_version: 15,
        db_options_batches: &[],
        setup_batches: &[
            "CREATE TABLE dbo.JobQueue (
                Id INT PRIMARY KEY,
                Status VARCHAR(20) NOT NULL
            );
            INSERT INTO dbo.JobQueue VALUES (1, 'Pending'), (2, 'Pending'), (3, 'Pending');",
        ],
        steps: &[
            // Worker A claims job 1 with UPDLOCK, ROWLOCK, READPAST
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "worker_a_claims_first_job",
                sql: "BEGIN TRAN;
                      SELECT TOP (1) Id FROM dbo.JobQueue WITH (UPDLOCK, ROWLOCK, READPAST)
                      WHERE Status = 'Pending' ORDER BY Id;",
                ordered: true,
            },
            // Worker B skips locked job 1 and claims job 2
            MultiSessionStep::Query {
                session: SessionSlot::B,
                label: "worker_b_skips_job1_claims_job2",
                sql: "SET LOCK_TIMEOUT 200;
                      BEGIN TRAN;
                      SELECT TOP (1) Id FROM dbo.JobQueue WITH (UPDLOCK, ROWLOCK, READPAST)
                      WHERE Status = 'Pending' ORDER BY Id;",
                ordered: true,
            },
            // Worker B trying to UPDLOCK job 1 directly times out with 1222
            MultiSessionStep::ExpectErrCode {
                session: SessionSlot::B,
                label: "worker_b_updlock_on_job1_times_out_1222",
                sql: "SELECT Id FROM dbo.JobQueue WITH (UPDLOCK, ROWLOCK) WHERE Id = 1;",
                expected_code: Some(1222),
            },
            // Both workers finish their own disjoint claimed rows and commit
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "worker_a_completes_job1",
                sql: "UPDATE dbo.JobQueue SET Status = 'Done' WHERE Id = 1; COMMIT TRAN;",
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::B,
                label: "worker_b_completes_job2",
                sql: "UPDATE dbo.JobQueue SET Status = 'Done' WHERE Id = 2; COMMIT TRAN;",
            },
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "both_claimed_jobs_committed_cleanly",
                sql: "SELECT Id, Status FROM dbo.JobQueue ORDER BY Id;",
                ordered: true,
            },
            // Uncommitted UPDATE on job 3: READPAST skips it, NOLOCK sees dirty write, NOWAIT hits 1222
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "session_a_updates_job3_uncommitted",
                sql: "BEGIN TRAN; UPDATE dbo.JobQueue SET Status = 'Running' WHERE Id = 3;",
            },
            MultiSessionStep::Query {
                session: SessionSlot::B,
                label: "readpast_skips_uncommitted_updated_row",
                sql: "SELECT Id, Status FROM dbo.JobQueue WITH (READPAST) ORDER BY Id;",
                ordered: true,
            },
            MultiSessionStep::Query {
                session: SessionSlot::B,
                label: "nolock_reads_uncommitted_write",
                sql: "SELECT Status FROM dbo.JobQueue WITH (NOLOCK) WHERE Id = 3;",
                ordered: true,
            },
            MultiSessionStep::ExpectErrCode {
                session: SessionSlot::B,
                label: "nowait_on_locked_row_returns_1222",
                sql: "SELECT Status FROM dbo.JobQueue WITH (NOWAIT) WHERE Id = 3;",
                expected_code: Some(1222),
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "session_a_rolls_back_job3",
                sql: "ROLLBACK TRAN;",
            },
            // HOLDLOCK holds shared lock until COMMIT, blocking Session B UPDATE
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "holdlock_reads_job3",
                sql: "BEGIN TRAN; SELECT Id, Status FROM dbo.JobQueue WITH (HOLDLOCK, ROWLOCK) WHERE Id = 3;",
                ordered: true,
            },
            MultiSessionStep::ExpectErrCode {
                session: SessionSlot::B,
                label: "update_blocked_by_holdlock_returns_1222",
                sql: "UPDATE dbo.JobQueue SET Status = 'Blocked' WHERE Id = 3;",
                expected_code: Some(1222),
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "session_a_commits_holdlock",
                sql: "COMMIT TRAN;",
            },
            // Conflicting hints rejected on both engines
            MultiSessionStep::ExpectErr {
                session: SessionSlot::A,
                label: "conflicting_nolock_and_holdlock_rejected",
                sql: "SELECT Id FROM dbo.JobQueue WITH (NOLOCK, HOLDLOCK);",
            },
        ],
    }
}

fn rcsi_non_blocking_reads_parity() -> MultiSessionDiffSuite {
    MultiSessionDiffSuite {
        name: "rcsi_non_blocking_reads_parity",
        category: "RCSI Isolation",
        min_sql_version: 15,
        db_options_batches: &["ALTER DATABASE [{db}] SET READ_COMMITTED_SNAPSHOT ON;"],
        setup_batches: &[
            "CREATE TABLE dbo.Accounts (
                AccountId INT PRIMARY KEY,
                Balance INT NOT NULL
            );
            INSERT INTO dbo.Accounts VALUES (1, 100), (2, 200);",
        ],
        steps: &[
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "sys_databases_reports_rcsi_on",
                sql: "SELECT is_read_committed_snapshot_on FROM sys.databases WHERE database_id = DB_ID();",
                ordered: true,
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "writer_updates_uncommitted",
                sql: "BEGIN TRAN; UPDATE dbo.Accounts SET Balance = 500 WHERE AccountId = 1;",
            },
            MultiSessionStep::Query {
                session: SessionSlot::B,
                label: "rcsi_reader_does_not_block_sees_committed_version",
                sql: "SET LOCK_TIMEOUT 200; SELECT Balance FROM dbo.Accounts WHERE AccountId = 1;",
                ordered: true,
            },
            MultiSessionStep::ExpectErrCode {
                session: SessionSlot::B,
                label: "readcommittedlock_hint_overrides_rcsi_and_blocks_1222",
                sql: "SELECT Balance FROM dbo.Accounts WITH (READCOMMITTEDLOCK) WHERE AccountId = 1;",
                expected_code: Some(1222),
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "writer_commits",
                sql: "COMMIT TRAN;",
            },
            MultiSessionStep::Query {
                session: SessionSlot::B,
                label: "rcsi_reader_sees_new_committed_version",
                sql: "SELECT Balance FROM dbo.Accounts WHERE AccountId = 1;",
                ordered: true,
            },
        ],
    }
}

fn snapshot_isolation_mvcc_and_3960_parity() -> MultiSessionDiffSuite {
    MultiSessionDiffSuite {
        name: "snapshot_isolation_mvcc_and_3960_parity",
        category: "SNAPSHOT Isolation",
        min_sql_version: 15,
        db_options_batches: &["ALTER DATABASE [{db}] SET ALLOW_SNAPSHOT_ISOLATION ON;"],
        setup_batches: &[
            "CREATE TABLE dbo.Accounts (
                AccountId INT PRIMARY KEY,
                Balance INT NOT NULL
            );
            INSERT INTO dbo.Accounts VALUES (1, 100), (2, 200);",
        ],
        steps: &[
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "sys_databases_reports_snapshot_on",
                sql: "SELECT snapshot_isolation_state, snapshot_isolation_state_desc FROM sys.databases WHERE database_id = DB_ID();",
                ordered: true,
            },
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "snapshot_reader_starts_tx_and_reads_initial",
                sql: "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;
                      BEGIN TRAN;
                      SELECT Balance FROM dbo.Accounts WHERE AccountId = 1;",
                ordered: true,
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::B,
                label: "concurrent_writer_commits_without_blocking",
                sql: "BEGIN TRAN; UPDATE dbo.Accounts SET Balance = 250 WHERE AccountId = 1; COMMIT TRAN;",
            },
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "snapshot_reader_still_sees_tx_start_version",
                sql: "SELECT Balance FROM dbo.Accounts WHERE AccountId = 1;",
                ordered: true,
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "snapshot_tx_updates_disjoint_row_ok",
                sql: "UPDATE dbo.Accounts SET Balance = 999 WHERE AccountId = 2;",
            },
            MultiSessionStep::ExpectErrCode {
                session: SessionSlot::A,
                label: "snapshot_tx_conflicting_update_fails_3960",
                sql: "UPDATE dbo.Accounts SET Balance = 999 WHERE AccountId = 1;",
                expected_code: Some(3960),
            },
            MultiSessionStep::Query {
                session: SessionSlot::A,
                label: "snapshot_tx_aborted_trancount_zero",
                sql: "SELECT @@TRANCOUNT;",
                ordered: true,
            },
            MultiSessionStep::Query {
                session: SessionSlot::B,
                label: "disjoint_row_rolled_back_on_3960_abort",
                sql: "SELECT AccountId, Balance FROM dbo.Accounts ORDER BY AccountId;",
                ordered: true,
            },
        ],
    }
}

fn snapshot_isolation_disallowed_3952_parity() -> MultiSessionDiffSuite {
    MultiSessionDiffSuite {
        name: "snapshot_isolation_disallowed_3952_parity",
        category: "SNAPSHOT Isolation",
        min_sql_version: 15,
        db_options_batches: &[],
        setup_batches: &[
            "CREATE TABLE dbo.Accounts (AccountId INT PRIMARY KEY, Balance INT NOT NULL);
             INSERT INTO dbo.Accounts VALUES (1, 100);",
        ],
        steps: &[
            MultiSessionStep::ExpectErrCode {
                session: SessionSlot::A,
                label: "snapshot_read_fails_3952_when_not_allowed",
                sql: "SET TRANSACTION ISOLATION LEVEL SNAPSHOT;
                      BEGIN TRAN;
                      SELECT Balance FROM dbo.Accounts WHERE AccountId = 1;",
                expected_code: Some(3952),
            },
            MultiSessionStep::ExecOk {
                session: SessionSlot::A,
                label: "cleanup_trancount",
                sql: "IF @@TRANCOUNT > 0 ROLLBACK TRAN;",
            },
        ],
    }
}

fn verbatim_definitions_strict_checks_and_hash_in_parity() -> DiffSuite {
    DiffSuite {
        name: "verbatim_definitions_strict_checks_and_hash_in_parity",
        category: "Verbatim Definitions, Strict Parity & Hash Subqueries",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.ModSrc (Id INT NOT NULL PRIMARY KEY, Note NVARCHAR(50));
             CREATE TABLE dbo.HashL (Id INT, Score INT);
             CREATE TABLE dbo.HashR (Id INT);
             CREATE TABLE dbo.HashREmpty (Id INT);
             CREATE TABLE dbo.HashRNull (Id INT);
             INSERT INTO dbo.HashL VALUES (1, 100), (2, 200), (3, 300), (NULL, 400);
             INSERT INTO dbo.HashR VALUES (1), (3);
             INSERT INTO dbo.HashRNull VALUES (1), (NULL);",
            "-- leading view comment\nCREATE VIEW dbo.v_DiffVerbatim\nAS\n    SELECT   Id, /* inline */ Note\n    FROM dbo.ModSrc; -- trailing",
            "/* proc header */\nCREATE PROCEDURE dbo.usp_DiffVerbatim\n    @Val INT = 1\nAS\nBEGIN\n    -- body comment\n    SELECT @Val AS ResultVal;\nEND;",
            "CREATE FUNCTION dbo.ufn_DiffVerbatim(@x INT)\nRETURNS INT\nAS\nBEGIN\n    -- double it\n    RETURN @x * 2;\nEND;",
            "CREATE TRIGGER dbo.trg_DiffVerbatim\nON dbo.ModSrc\nAFTER INSERT\nAS\nBEGIN\n    -- noop trigger\n    SET NOCOUNT ON;\nEND;",
        ],
        steps: &[
            DiffStep::Query {
                label: "verbatim_object_definition_and_sql_modules_view",
                sql: "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.v_DiffVerbatim')),
                             (SELECT definition FROM sys.sql_modules WHERE object_id = OBJECT_ID('dbo.v_DiffVerbatim'));",
                ordered: true,
            },
            DiffStep::Query {
                label: "verbatim_object_definition_and_sql_modules_proc",
                sql: "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.usp_DiffVerbatim')),
                             (SELECT definition FROM sys.sql_modules WHERE object_id = OBJECT_ID('dbo.usp_DiffVerbatim'));",
                ordered: true,
            },
            DiffStep::Query {
                label: "verbatim_object_definition_and_sql_modules_func",
                sql: "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.ufn_DiffVerbatim')),
                             (SELECT definition FROM sys.sql_modules WHERE object_id = OBJECT_ID('dbo.ufn_DiffVerbatim'));",
                ordered: true,
            },
            DiffStep::Query {
                label: "verbatim_object_definition_and_sql_modules_trigger",
                sql: "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.trg_DiffVerbatim')),
                             (SELECT definition FROM sys.sql_modules WHERE object_id = OBJECT_ID('dbo.trg_DiffVerbatim'));",
                ordered: true,
            },
            DiffStep::ExecOk {
                label: "alter_view_verbatim",
                sql: "ALTER VIEW dbo.v_DiffVerbatim\nAS\n    SELECT Id FROM dbo.ModSrc; -- altered",
            },
            DiffStep::Query {
                label: "verbatim_altered_view_definition",
                sql: "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.v_DiffVerbatim'));",
                ordered: true,
            },
            DiffStep::Query {
                label: "hash_in_subquery_three_valued_nulls_and_empty_set",
                sql: "SELECT
                          (SELECT COUNT(*) FROM dbo.HashL WHERE Id IN (SELECT Id FROM dbo.HashR)) AS InCnt,
                          (SELECT COUNT(*) FROM dbo.HashL WHERE Id NOT IN (SELECT Id FROM dbo.HashR)) AS NotInCnt,
                          (SELECT COUNT(*) FROM dbo.HashL WHERE Id NOT IN (SELECT Id FROM dbo.HashRNull)) AS NotInNullCnt,
                          (SELECT COUNT(*) FROM dbo.HashL WHERE Id IN (SELECT Id FROM dbo.HashRNull)) AS InNullCnt,
                          (SELECT COUNT(*) FROM dbo.HashL WHERE Id NOT IN (SELECT Id FROM dbo.HashREmpty)) AS NotInEmptyCnt;",
                ordered: true,
            },
            DiffStep::Query {
                label: "three_way_comma_join_and_order_by",
                sql: "SELECT a.Id, a.Score
                      FROM dbo.HashL a, dbo.HashR b, dbo.HashR c
                      WHERE a.Id = b.Id AND b.Id = c.Id
                      ORDER BY a.Score DESC;",
                ordered: true,
            },
            DiffStep::ExpectErrCode {
                label: "xml_explicit_int_conversion_error_529",
                sql: "SELECT CAST(42 AS XML);",
                expected_code: Some(529),
            },
            DiffStep::ExpectErrCode {
                label: "xml_implicit_var_conversion_error_257",
                sql: "DECLARE @x XML = '<a/>'; DECLARE @s VARCHAR(50) = @x;",
                expected_code: Some(257),
            },
            DiffStep::ExpectErrCode {
                label: "xml_malformed_fragment_error_9436",
                sql: "DECLARE @x XML = '<a></b>';",
                expected_code: Some(9436),
            },
            DiffStep::ExpectErrCode {
                label: "schemabinding_star_error_1054",
                sql: "CREATE VIEW dbo.v_BadStar WITH SCHEMABINDING AS SELECT * FROM dbo.ModSrc;",
                expected_code: Some(1054),
            },
            DiffStep::ExpectErrCode {
                label: "schemabinding_one_part_name_error_4512",
                sql: "CREATE VIEW dbo.v_BadOnePart WITH SCHEMABINDING AS SELECT Id FROM ModSrc;",
                expected_code: Some(4512),
            },
            DiffStep::ExpectErrCode {
                label: "identifier_over_128_chars_error_103",
                sql: "CREATE TABLE dbo.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (Id INT);",
                expected_code: Some(103),
            },
        ],
    }
}

fn generic_parity_matrices() -> DiffSuite {
    DiffSuite {
        name: "generic_parity_matrices",
        category: "Generic Parity Matrices",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.M_CompositeUq (
                 RowId INT PRIMARY KEY,
                 K1 INT NULL,
                 K2 INT NULL,
                 K3 INT NULL,
                 CONSTRAINT UQ_M_CompositeUq UNIQUE (K1, K2, K3)
             );
             CREATE TABLE dbo.M_CoerceSrc (
                 Id INT PRIMARY KEY,
                 Qty DECIMAL(13, 4),
                 WideDec DECIMAL(18, 6),
                 RawXml VARCHAR(100)
             );
             INSERT INTO dbo.M_CoerceSrc VALUES (1, 5000.00, 123.456789, '<Envelope  id = ''7'' />');
             CREATE TABLE dbo.M_CoerceDst (
                 PathName VARCHAR(20) PRIMARY KEY,
                 Qty DECIMAL(18, 6),
                 NarrowDec DECIMAL(18, 2),
                 Doc XML
             );
             CREATE TABLE dbo.M_Groups (GroupId INT PRIMARY KEY);
             CREATE TABLE dbo.M_Items (GroupId INT, Amt INT);
             INSERT INTO dbo.M_Groups VALUES (1), (2), (3);
             INSERT INTO dbo.M_Items VALUES (1, 10), (1, 20), (2, 5);",
            "CREATE FUNCTION dbo.M_FnScale(@v INT, @mult INT = 3)
             RETURNS INT
             AS
             BEGIN
                 RETURN @v * @mult;
             END;",
            "CREATE FUNCTION dbo.M_FnInlineCte(@gid INT, @minAmt INT = 1)
             RETURNS TABLE
             AS
             RETURN
             (
                 WITH Filtered AS (
                     SELECT GroupId, Amt FROM dbo.M_Items
                     WHERE GroupId = @gid AND Amt >= @minAmt
                 )
                 SELECT GroupId, SUM(Amt) AS SumAmt
                 FROM Filtered
                 GROUP BY GroupId
             );",
            "CREATE FUNCTION dbo.M_FnMultiStmt(@gid INT, @prefix VARCHAR(10) = 'G')
             RETURNS @out TABLE (GroupId INT, Label VARCHAR(20))
             AS
             BEGIN
                 IF EXISTS (SELECT 1 FROM dbo.M_Items WHERE GroupId = @gid)
                     INSERT INTO @out VALUES (@gid, @prefix + '-' + CAST(@gid AS VARCHAR(10)));
                 RETURN;
             END;",
            "CREATE PROCEDURE dbo.M_EmitSrc
             AS
             BEGIN
                 SELECT 'exec' AS PathName, Qty, WideDec, RawXml FROM dbo.M_CoerceSrc;
             END;",
        ],
        steps: &[
            // 1. Built-in scalar NULL propagation across string, math, date, and JSON builtins
            DiffStep::Query {
                label: "null_propagation_string_math_date_json",
                sql: "DECLARE @nullPath NVARCHAR(20) = NULL;
                      SELECT
                          LTRIM(NULL) AS s_ltrim,
                          RTRIM(NULL) AS s_rtrim,
                          TRIM(NULL) AS s_trim,
                          LEFT('abcdef', NULL) AS s_left,
                          RIGHT('abcdef', NULL) AS s_right,
                          STR(12.34, NULL, 2) AS s_str_len,
                          STR(12.34, 6, NULL) AS s_str_dec,
                          FORMAT(1234, @nullPath) AS s_format,
                          STRING_ESCAPE(NULL, 'json') AS s_escape,
                          ROUND(1.234, NULL) AS m_round,
                          JSON_VALUE(NULL, '$.a') AS j_val,
                          JSON_QUERY(NULL, '$.a') AS j_qry,
                          JSON_MODIFY(NULL, '$.a', 2) AS j_mod,
                          DATEADD(DAY, CAST(NULL AS INT), '2025-01-01') AS d_add,
                          DATEDIFF(DAY, '2025-01-01', CAST(NULL AS DATE)) AS d_diff;",
                ordered: true,
            },
            // 2. DML x Type-Coercion cross-path parity (VALUES, SELECT, EXEC, UPDATE, MERGE)
            DiffStep::ExecOk {
                label: "dml_coercion_all_five_write_paths",
                sql: "INSERT INTO dbo.M_CoerceDst VALUES ('values', 5000.00, 123.456789, '<Envelope  id = ''7'' />');
                      INSERT INTO dbo.M_CoerceDst SELECT 'select', Qty, WideDec, RawXml FROM dbo.M_CoerceSrc;
                      INSERT INTO dbo.M_CoerceDst EXEC dbo.M_EmitSrc;
                      INSERT INTO dbo.M_CoerceDst VALUES ('update', NULL, NULL, NULL);
                      UPDATE d SET d.Qty = s.Qty, d.NarrowDec = s.WideDec, d.Doc = s.RawXml
                      FROM dbo.M_CoerceDst d CROSS JOIN dbo.M_CoerceSrc s
                      WHERE d.PathName = 'update';
                      MERGE INTO dbo.M_CoerceDst AS tgt
                      USING (SELECT 'merge_ins' AS PathName, Qty, WideDec, RawXml FROM dbo.M_CoerceSrc) AS src
                      ON tgt.PathName = src.PathName
                      WHEN NOT MATCHED THEN INSERT (PathName, Qty, NarrowDec, Doc)
                          VALUES (src.PathName, src.Qty, src.WideDec, src.RawXml);
                      INSERT INTO dbo.M_CoerceDst VALUES ('merge_upd', NULL, NULL, NULL);
                      MERGE INTO dbo.M_CoerceDst AS tgt
                      USING (SELECT 'merge_upd' AS PathName, Qty, WideDec, RawXml FROM dbo.M_CoerceSrc) AS src
                      ON tgt.PathName = src.PathName
                      WHEN MATCHED THEN UPDATE SET tgt.Qty = src.Qty, tgt.NarrowDec = src.WideDec, tgt.Doc = src.RawXml;",
            },
            DiffStep::Query {
                label: "dml_coercion_cross_path_formatted_values_match_sqlserver",
                sql: "SELECT
                          PathName,
                          CAST(Qty AS VARCHAR(30)) AS QtyStr,
                          CAST(NarrowDec AS VARCHAR(30)) AS NarrowStr,
                          CAST(Doc AS NVARCHAR(MAX)) AS XmlStr
                      FROM dbo.M_CoerceDst
                      ORDER BY PathName;",
                ordered: true,
            },
            // 3. Composite UNIQUE cardinality (repeat individual cols OK, duplicate tuple fails, NULL tuple semantics)
            DiffStep::ExecOk {
                label: "composite_unique_distinct_tuples_with_repeated_columns",
                sql: "INSERT INTO dbo.M_CompositeUq (RowId, K1, K2, K3) VALUES
                          (1, 10, 100, 1),
                          (2, 10, 100, 2),
                          (3, 10, 200, 1),
                          (4, 20, 100, 1),
                          (5, 10, NULL, 1),
                          (6, 20, NULL, 1);",
            },
            DiffStep::ExpectErr {
                label: "composite_unique_rejects_duplicate_tuple_insert",
                sql: "INSERT INTO dbo.M_CompositeUq (RowId, K1, K2, K3) VALUES (7, 10, 100, 1);",
            },
            DiffStep::ExpectErr {
                label: "composite_unique_rejects_duplicate_null_tuple_insert",
                sql: "INSERT INTO dbo.M_CompositeUq (RowId, K1, K2, K3) VALUES (8, 10, NULL, 1);",
            },
            DiffStep::ExpectErr {
                label: "composite_unique_rejects_duplicate_tuple_update",
                sql: "UPDATE dbo.M_CompositeUq SET K3 = 1 WHERE RowId = 2;",
            },
            DiffStep::ExecOk {
                label: "composite_unique_drop_constraint_allows_duplicate",
                sql: "ALTER TABLE dbo.M_CompositeUq DROP CONSTRAINT UQ_M_CompositeUq;
                      INSERT INTO dbo.M_CompositeUq (RowId, K1, K2, K3) VALUES (9, 10, 100, 1);",
            },
            // 4. XML canonicalization corpus
            DiffStep::Query {
                label: "xml_canonicalization_forms",
                sql: "SELECT
                          CAST(CAST('<Empty />' AS XML) AS NVARCHAR(MAX)) AS x1,
                          CAST(CAST('<Item  id = ''7''  />' AS XML) AS NVARCHAR(MAX)) AS x2,
                          CAST(CAST('<Root><Child>ok</Child></Root >' AS XML) AS NVARCHAR(MAX)) AS x3,
                          CAST(CAST('<A /><B />' AS XML) AS NVARCHAR(MAX)) AS x4;",
                ordered: true,
            },
            // 5. Routine composition: DEFAULT keyword + CROSS/OUTER APPLY on Inline-CTE and Multi-Stmt TVFs
            DiffStep::Query {
                label: "routine_default_args_and_cross_outer_apply",
                sql: "SELECT
                          g.GroupId,
                          dbo.M_FnScale(g.GroupId, DEFAULT) AS Scaled,
                          c.SumAmt,
                          m.Label
                      FROM dbo.M_Groups g
                      OUTER APPLY (SELECT SumAmt FROM dbo.M_FnInlineCte(g.GroupId, DEFAULT)) c
                      OUTER APPLY (SELECT Label FROM dbo.M_FnMultiStmt(g.GroupId, DEFAULT)) m
                      ORDER BY g.GroupId;",
                ordered: true,
            },
            // 6. @@ROWCOUNT statement semantics (IF, WHILE, SET, SELECT @v, DECLARE, PRINT, TRAN, TRY/CATCH)
            DiffStep::Query {
                label: "rowcount_statement_transitions",
                sql: "DECLARE @s1 VARCHAR(20) = 'DEL', @rc1 INT, @s2 VARCHAR(20) = 'DEL', @rc2 INT,
                              @r_decl_noinit INT, @r_decl_init INT, @r_set INT, @r_sel INT,
                              @r_print INT, @r_tran INT, @r_try INT, @r_catch INT, @r_while_brk INT;
                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      IF @@ROWCOUNT = 0 BEGIN SET @s1 = 'MISS'; END;
                      SET @rc1 = @@ROWCOUNT;

                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId = 999;
                      IF @@ROWCOUNT = 0 BEGIN SET @s2 = 'MISS'; END;
                      SET @rc2 = @@ROWCOUNT;

                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      DECLARE @p1 INT;
                      SET @r_decl_noinit = @@ROWCOUNT;

                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      DECLARE @p2 INT = 1;
                      SET @r_decl_init = @@ROWCOUNT;

                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      SET @p1 = 2;
                      SET @r_set = @@ROWCOUNT;

                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      SELECT @p1 = 3;
                      SET @r_sel = @@ROWCOUNT;

                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      PRINT 'rc';
                      SET @r_print = @@ROWCOUNT;

                      UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      BEGIN TRAN;
                      SET @r_tran = @@ROWCOUNT;
                      COMMIT TRAN;

                      BEGIN TRY
                          UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                      END TRY
                      BEGIN CATCH
                      END CATCH;
                      SET @r_try = @@ROWCOUNT;

                      BEGIN TRY
                          UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2;
                          RAISERROR('err', 16, 1);
                      END TRY
                      BEGIN CATCH
                          SET @r_catch = @@ROWCOUNT;
                      END CATCH;

                      WHILE 1 = 1 BEGIN UPDATE dbo.M_Groups SET GroupId = GroupId WHERE GroupId <= 2; BREAK; END;
                      SET @r_while_brk = @@ROWCOUNT;

                      SELECT @rc1, @s1, @rc2, @s2, @r_decl_noinit, @r_decl_init,
                             @r_set, @r_sel, @r_print, @r_tran, @r_try, @r_catch, @r_while_brk;",
                ordered: true,
            },
            // 7. BINARY / VARBINARY to integer, BIT, and MONEY casts (rightmost-N-byte truncation + zero-padding)
            DiffStep::Query {
                label: "binary_to_integer_bit_and_money_casts",
                sql: "SELECT
                          CAST(HASHBYTES('SHA2_256', 'hello') AS BIGINT) AS sha256_bigint,
                          CAST(HASHBYTES('SHA2_256', 'hello') AS INT) AS sha256_int,
                          CAST(HASHBYTES('SHA2_256', 'hello') AS SMALLINT) AS sha256_smallint,
                          CAST(HASHBYTES('SHA2_256', 'hello') AS TINYINT) AS sha256_tinyint,
                          CAST(HASHBYTES('SHA2_256', '') AS BIGINT) AS sha256_empty_bigint,
                          CAST(0x0102030405060708090A AS BIGINT) AS ten_byte_bigint,
                          CAST(0x0102030405 AS INT) AS five_byte_int,
                          CAST(0x010203 AS SMALLINT) AS three_byte_smallint,
                          CAST(0x01FF AS TINYINT) AS two_byte_tinyint,
                          CAST(0xFF AS SMALLINT) AS ff_smallint,
                          CAST(0xFF AS INT) AS ff_int,
                          CAST(0xFF AS BIGINT) AS ff_bigint,
                          CAST(0xFFFF AS INT) AS ffff_int,
                          CAST(0xFFFFFFFF AS BIGINT) AS ffffffff_bigint,
                          CAST(0xFFFFFFFFFFFFFFFF AS BIGINT) AS ff8_bigint,
                          CAST(0x8000000000000000 AS BIGINT) AS min_i64,
                          CAST(0x AS BIGINT) AS empty_bigint,
                          CAST(0x0100 AS BIT) AS bit_high_only,
                          CAST(0x0001 AS BIT) AS bit_low_one,
                          CAST(0x010000000000002710 AS MONEY) AS money_9byte,
                          CAST(0x0100002710 AS SMALLMONEY) AS smallmoney_5byte;",
                ordered: true,
            },
            // 8. CAST / CONVERT Tier 1 & Tier 2 parity (64-bit BIGINT literals, BE binary, rounding, CONVERT styles, UUID/BIT)
            DiffStep::Query {
                label: "cast_convert_tier1_tier2_parity",
                sql: "SELECT
                          CAST(72623859790382856 AS BIGINT) AS big_exact,
                          CAST(CAST(72623859790382856 AS BIGINT) AS BINARY(8)) AS big_bin8,
                          CAST(CAST(72623859790382856 AS BIGINT) AS BINARY(4)) AS big_bin4,
                          CAST(CAST(1 AS BIT) AS DECIMAL(18,2)) AS bit_dec,
                          CAST(CAST(1 AS BIT) AS BINARY(4)) AS bit_bin4,
                          CAST(CAST(1 AS BIT) AS VARBINARY(16)) AS bit_varbin,
                          CAST(CAST(16909060 AS INT) AS BINARY(4)) AS int_bin4,
                          CAST(CAST(-1 AS INT) AS BINARY(8)) AS neg_int_bin8,
                          CAST(CAST(-1 AS SMALLINT) AS VARBINARY(16)) AS neg_sm_varbin,
                          CAST(CAST(12.5 AS FLOAT) AS BINARY(8)) AS flt_bin8,
                          CAST(CAST(12.3456 AS MONEY) AS BINARY(8)) AS mny_bin8,
                          CAST('12.345' AS DECIMAL(18,2)) AS dec_round,
                          CAST(CAST(-1.5000 AS MONEY) AS INT) AS mny_round_int,
                          CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS INT) AS dt_round_int,
                          CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS SMALLDATETIME) AS sdt_round,
                          CONVERT(VARCHAR(64), CAST(0x0102ABFF AS VARBINARY(16)), 1) AS hex_s1,
                          CONVERT(VARCHAR(64), CAST(0x0102ABFF AS VARBINARY(16)), 2) AS hex_s2,
                          CONVERT(VARBINARY(16), '0102ABFF', 2) AS bin_s2,
                          CONVERT(VARCHAR(30), CAST(1234567.89 AS MONEY), 1) AS mny_s1,
                          CONVERT(VARCHAR(30), CAST(1234567.89 AS MONEY), 2) AS mny_s2,
                          CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 0) AS dt_s0,
                          CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 1) AS dt_s1,
                          CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 23) AS dt_s23,
                          CAST('' AS FLOAT) AS empty_flt,
                          CAST('  42  ' AS FLOAT) AS spaced_flt,
                          CAST('' AS MONEY) AS empty_mny,
                          CAST('' AS TIME(3)) AS empty_time,
                          CAST(CAST('12345678-1234-1234-1234-1234567890ab' AS UNIQUEIDENTIFIER) AS VARCHAR(40)) AS uuid_upper,
                          CAST(CAST('12345678-1234-1234-1234-1234567890AB' AS UNIQUEIDENTIFIER) AS VARBINARY(16)) AS uuid_bin;",
                ordered: true,
            },
            // 9. OBJECT_ID(name, type) discrimination & CREATE PROCEDURE computed-column compile-time check (Msg 271)
            DiffStep::Query {
                label: "object_id_type_discrimination_matrix",
                sql: "SELECT
                          CASE WHEN OBJECT_ID('dbo.M_Groups', 'U') IS NOT NULL THEN 1 ELSE 0 END AS tbl_u,
                          CASE WHEN OBJECT_ID('dbo.M_Groups', 'V') IS NOT NULL THEN 1 ELSE 0 END AS tbl_v,
                          CASE WHEN OBJECT_ID('dbo.M_FnScale', 'FN') IS NOT NULL THEN 1 ELSE 0 END AS sc_fn,
                          CASE WHEN OBJECT_ID('dbo.M_FnScale', 'IF') IS NOT NULL THEN 1 ELSE 0 END AS sc_if,
                          CASE WHEN OBJECT_ID('dbo.M_FnInlineCte', 'FN') IS NOT NULL THEN 1 ELSE 0 END AS in_fn,
                          CASE WHEN OBJECT_ID('dbo.M_FnInlineCte', 'IF') IS NOT NULL THEN 1 ELSE 0 END AS in_if,
                          CASE WHEN OBJECT_ID('dbo.M_FnMultiStmt', 'FN') IS NOT NULL THEN 1 ELSE 0 END AS ms_fn,
                          CASE WHEN OBJECT_ID('dbo.M_FnMultiStmt', 'TF') IS NOT NULL THEN 1 ELSE 0 END AS ms_tf,
                          CASE WHEN OBJECT_ID('dbo.M_EmitSrc', 'P') IS NOT NULL THEN 1 ELSE 0 END AS pr_p,
                          CASE WHEN OBJECT_ID('dbo.M_EmitSrc', 'FN') IS NOT NULL THEN 1 ELSE 0 END AS pr_fn;",
                ordered: true,
            },
            DiffStep::ExecOk {
                label: "create_computed_column_table_for_proc_check",
                sql: "CREATE TABLE dbo.M_CompTbl (Id INT, BaseVal INT, CalcVal AS (BaseVal * 2) PERSISTED);",
            },
            DiffStep::ExpectErrCode {
                label: "create_proc_rejects_static_insert_computed_col_271",
                sql: "CREATE PROCEDURE dbo.M_BadInsert AS BEGIN INSERT INTO dbo.M_CompTbl (Id, BaseVal, CalcVal) VALUES (1, 2, 4); END;",
                expected_code: Some(271),
            },
            DiffStep::ExpectErrCode {
                label: "create_proc_rejects_static_update_computed_col_271",
                sql: "CREATE PROCEDURE dbo.M_BadUpdate AS BEGIN UPDATE t SET t.CalcVal = 4 FROM dbo.M_CompTbl t WHERE t.Id = 1; END;",
                expected_code: Some(271),
            },
            DiffStep::ExecOk {
                label: "create_proc_allows_dynamic_sql_targeting_computed_col",
                sql: "CREATE PROCEDURE dbo.M_DynOk AS BEGIN EXEC('INSERT INTO dbo.M_CompTbl (Id, BaseVal, CalcVal) VALUES (1, 2, 4)'); END;",
            },
            // 10. Built-in TVF NULL semantics (STRING_SPLIT & OPENJSON)
            DiffStep::Query {
                label: "tvf_string_split_and_openjson_null_empty_semantics",
                sql: "SELECT
                          (SELECT COUNT(*) FROM STRING_SPLIT(CAST(NULL AS NVARCHAR(MAX)), ',')) AS split_null,
                          (SELECT COUNT(*) FROM STRING_SPLIT(CAST(NULL AS VARCHAR(100)), ',')) AS split_null_vc,
                          (SELECT COUNT(*) FROM STRING_SPLIT('', ',')) AS split_empty_cnt,
                          (SELECT COUNT(*) FROM OPENJSON(CAST(NULL AS NVARCHAR(MAX)))) AS oj_null,
                          (SELECT COUNT(*) FROM OPENJSON(CAST(NULL AS NVARCHAR(MAX))) WITH (Id INT '$.id')) AS oj_with_null;",
                ordered: true,
            },
            DiffStep::ExpectErrCode {
                label: "string_split_null_separator_errors_214",
                sql: "SELECT [value] FROM STRING_SPLIT('a,b', CAST(NULL AS NVARCHAR(1)));",
                expected_code: Some(214),
            },
            DiffStep::ExpectErrCode {
                label: "string_split_null_input_and_null_separator_errors_214",
                sql: "SELECT [value] FROM STRING_SPLIT(CAST(NULL AS NVARCHAR(MAX)), CAST(NULL AS NVARCHAR(1)));",
                expected_code: Some(214),
            },
            // 11. UPDATE / DELETE ... OUTPUT ... INTO referencing joined FROM/JOIN aliases (TVPs, tables, self-joins)
            DiffStep::ExecOk {
                label: "setup_update_delete_output_join_schema",
                sql: "CREATE TYPE dbo.M_ItemUpdates AS TABLE (Seq INT NOT NULL, Id INT NOT NULL, Name VARCHAR(50) NOT NULL);
                      CREATE TABLE dbo.M_OutItems (Id INT NOT NULL PRIMARY KEY, Name VARCHAR(50) NOT NULL, Active BIT NOT NULL);
                      INSERT INTO dbo.M_OutItems VALUES (1, 'OldOne', 1), (2, 'InactiveTwo', 0), (3, 'OldThree', 1);",
            },
            DiffStep::ExecOk {
                label: "setup_update_output_tvp_proc",
                sql: "CREATE PROCEDURE dbo.M_UpdateOutItems
                          @Updates dbo.M_ItemUpdates READONLY
                      AS
                      BEGIN
                          SET NOCOUNT ON;
                          CREATE TABLE #Results (Seq INT NOT NULL, Id INT NOT NULL, OldName VARCHAR(50) NOT NULL, NewName VARCHAR(50) NOT NULL, Status VARCHAR(20) NOT NULL);

                          UPDATE T
                          SET T.Name = S.Name
                          OUTPUT S.Seq, inserted.Id, deleted.Name, inserted.Name, 'UPDATE'
                          INTO #Results (Seq, Id, OldName, NewName, Status)
                          FROM dbo.M_OutItems T
                          JOIN @Updates S
                            ON T.Id = S.Id
                           AND T.Active = 1;

                          SELECT Seq, Id, OldName, NewName, Status
                          FROM #Results
                          ORDER BY Seq;
                      END;",
            },
            DiffStep::Query {
                label: "update_output_into_joined_tvp_alias_matches",
                sql: "DECLARE @U dbo.M_ItemUpdates;
                      INSERT INTO @U VALUES (10, 1, 'NewOne'), (20, 2, 'SkipInactive'), (30, 3, 'NewThree');
                      EXEC dbo.M_UpdateOutItems @Updates = @U;",
                ordered: true,
            },
            DiffStep::Query {
                label: "update_output_into_joined_tvp_alias_zero_matches",
                sql: "DECLARE @U dbo.M_ItemUpdates;
                      INSERT INTO @U VALUES (99, 2, 'StillInactive');
                      EXEC dbo.M_UpdateOutItems @Updates = @U;",
                ordered: true,
            },
            DiffStep::Query {
                label: "update_output_joined_source_wildcard_and_self_join",
                sql: "CREATE TABLE #Src (Seq INT, Id INT, NewLabel VARCHAR(50));
                      INSERT INTO #Src VALUES (5, 1, 'WildOne');
                      CREATE TABLE #OutWild (Seq INT, Id INT, NewLabel VARCHAR(50));
                      UPDATE T
                      SET T.Name = S.NewLabel
                      OUTPUT S.*
                      INTO #OutWild (Seq, Id, NewLabel)
                      FROM dbo.M_OutItems T
                      JOIN #Src S ON T.Id = S.Id;

                      CREATE TABLE #SelfOut (PeerId INT, UpdatedId INT, OldName VARCHAR(50), NewName VARCHAR(50));
                      UPDATE T
                      SET T.Name = P.Name
                      OUTPUT P.Id, inserted.Id, deleted.Name, inserted.Name
                      INTO #SelfOut (PeerId, UpdatedId, OldName, NewName)
                      FROM dbo.M_OutItems T
                      JOIN dbo.M_OutItems P ON P.Id = T.Id + 2
                      WHERE T.Id = 1;

                      SELECT w.Seq, w.Id, w.NewLabel, s.PeerId, s.UpdatedId, s.OldName, s.NewName
                      FROM #OutWild w
                      CROSS JOIN #SelfOut s;",
                ordered: true,
            },
            DiffStep::Query {
                label: "delete_output_into_joined_tvp_alias",
                sql: "DECLARE @Del dbo.M_ItemUpdates;
                      INSERT INTO @Del VALUES (77, 3, 'IgnoreName');
                      CREATE TABLE #DelOut (Seq INT, Id INT, OldName VARCHAR(50));
                      DELETE T
                      OUTPUT S.Seq, deleted.Id, deleted.Name
                      INTO #DelOut (Seq, Id, OldName)
                      FROM dbo.M_OutItems T
                      JOIN @Del S ON T.Id = S.Id;
                      SELECT Seq, Id, OldName FROM #DelOut ORDER BY Seq;",
                ordered: true,
            },
            DiffStep::ExpectErrCode {
                label: "update_output_rejects_target_alias_reference_4104",
                sql: "DECLARE @U dbo.M_ItemUpdates;
                      INSERT INTO @U VALUES (1, 1, 'X');
                      UPDATE T
                      SET T.Name = S.Name
                      OUTPUT T.Name
                      FROM dbo.M_OutItems T
                      JOIN @U S ON T.Id = S.Id;",
                expected_code: Some(4104),
            },
        ],
    }
}

fn fk_set_default_and_unique_batch_parity() -> DiffSuite {
    DiffSuite {
        name: "fk_set_default_and_unique_batch_parity",
        category: "Foreign Keys, SET DEFAULT & Batch UNIQUE/CPK",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.FkParents (
                Id INT PRIMARY KEY,
                Label NVARCHAR(50) NOT NULL
            );
            INSERT INTO dbo.FkParents VALUES (0, N'DefaultParent'), (1, N'Alpha'), (2, N'Beta'), (3, N'Gamma');

            CREATE TABLE dbo.FkChildDefault (
                Id INT PRIMARY KEY,
                ParentId INT NOT NULL DEFAULT 0
                    REFERENCES dbo.FkParents(Id) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT
            );
            INSERT INTO dbo.FkChildDefault VALUES (10, 1), (11, 2), (12, 3);

            CREATE TABLE dbo.FkChildMissingDefault (
                Id INT PRIMARY KEY,
                ParentId INT NOT NULL DEFAULT 999
                    REFERENCES dbo.FkParents(Id) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT
            );
            INSERT INTO dbo.FkChildMissingDefault VALUES (20, 3);

            CREATE TABLE dbo.FkParentsNullable (Id INT PRIMARY KEY);
            INSERT INTO dbo.FkParentsNullable VALUES (10), (20);
            CREATE TABLE dbo.FkChildNoDefNullable (
                Id INT PRIMARY KEY,
                ParentId INT NULL REFERENCES dbo.FkParentsNullable(Id) ON DELETE SET DEFAULT
            );
            INSERT INTO dbo.FkChildNoDefNullable VALUES (1, 10);

            CREATE TABLE dbo.FkParentsNotNull (Id INT PRIMARY KEY);
            INSERT INTO dbo.FkParentsNotNull VALUES (10);

            CREATE TABLE dbo.FkCascadeParent (Id INT PRIMARY KEY);
            INSERT INTO dbo.FkCascadeParent VALUES (1), (2), (3);
            CREATE TABLE dbo.FkCascadeChild (
                K1 INT NOT NULL,
                K2 INT NOT NULL,
                ParentId INT NOT NULL REFERENCES dbo.FkCascadeParent(Id) ON DELETE CASCADE,
                Code NVARCHAR(40) UNIQUE,
                PRIMARY KEY (K1, K2)
            );

            CREATE TABLE dbo.FkCompParent (A INT NOT NULL, B INT NOT NULL, PRIMARY KEY (A, B));
            INSERT INTO dbo.FkCompParent VALUES (0, 0), (1, 10), (2, 20);
            CREATE TABLE dbo.FkCompChild (
                Id INT PRIMARY KEY,
                PA INT NOT NULL DEFAULT 0,
                PB INT NOT NULL DEFAULT 0,
                FOREIGN KEY (PA, PB) REFERENCES dbo.FkCompParent(A, B)
                    ON DELETE SET DEFAULT ON UPDATE SET DEFAULT
            );
            INSERT INTO dbo.FkCompChild VALUES (1, 1, 10), (2, 2, 20);

            CREATE TABLE dbo.FkSelfOrg (
                Id INT PRIMARY KEY,
                MgrId INT NULL REFERENCES dbo.FkSelfOrg(Id)
            );

            CREATE TABLE dbo.UqNullTest (
                Id INT PRIMARY KEY,
                Tag NVARCHAR(20) UNIQUE
            );

            CREATE TABLE dbo.FkAlterChild (
                Id INT PRIMARY KEY,
                ParentId INT NOT NULL
            );

            CREATE TABLE dbo.TombstoneItems (
                Id INT PRIMARY KEY,
                Code NVARCHAR(40) UNIQUE,
                Payload NVARCHAR(MAX)
            );
            INSERT INTO dbo.TombstoneItems VALUES
                (1, N'k1', REPLICATE(N'x', 2000)),
                (2, N'k2', REPLICATE(N'y', 2000)),
                (3, N'k3', REPLICATE(N'z', 2000));",
        ],
        steps: &[
            // 1. ON DELETE SET DEFAULT applies column DEFAULT (0), not NULL
            DiffStep::ExecOk {
                label: "fk_on_delete_set_default_valid",
                sql: "DELETE FROM dbo.FkParents WHERE Id = 1;",
            },
            // 2. ON UPDATE SET DEFAULT applies column DEFAULT (0), not NULL
            DiffStep::ExecOk {
                label: "fk_on_update_set_default_valid",
                sql: "UPDATE dbo.FkParents SET Id = 22 WHERE Id = 2;",
            },
            DiffStep::Query {
                label: "fk_verify_set_default_values",
                sql: "SELECT Id, ParentId FROM dbo.FkChildDefault ORDER BY Id;",
                ordered: true,
            },
            // 3. Deleting the default parent row itself fails with FK error 547 (would still reference 0)
            DiffStep::ExpectErrCode {
                label: "fk_on_delete_default_parent_itself_errors_547",
                sql: "DELETE FROM dbo.FkParents WHERE Id = 0;",
                expected_code: Some(547),
            },
            // 4. ON DELETE / ON UPDATE SET DEFAULT when DEFAULT value (999) does not exist in parent -> 547
            DiffStep::ExpectErrCode {
                label: "fk_on_delete_set_default_missing_parent_547",
                sql: "DELETE FROM dbo.FkParents WHERE Id = 3;",
                expected_code: Some(547),
            },
            DiffStep::ExpectErrCode {
                label: "fk_on_update_set_default_missing_parent_547",
                sql: "UPDATE dbo.FkParents SET Id = 33 WHERE Id = 3;",
                expected_code: Some(547),
            },
            // 5. Nullable column with NO DEFAULT -> sets NULL on delete
            DiffStep::ExecOk {
                label: "fk_on_delete_set_default_nullable_no_default_sets_null",
                sql: "DELETE FROM dbo.FkParentsNullable WHERE Id = 10;",
            },
            DiffStep::Query {
                label: "fk_verify_nullable_no_default_is_null",
                sql: "SELECT Id, ParentId FROM dbo.FkChildNoDefNullable ORDER BY Id;",
                ordered: true,
            },
            // 6. NOT NULL column with NO DEFAULT cannot create SET DEFAULT FK -> Error 1762
            DiffStep::ExpectErrCode {
                label: "fk_create_set_default_notnull_no_default_errors_1762",
                sql: "CREATE TABLE dbo.FkChildNoDefNotNull (
                          Id INT PRIMARY KEY,
                          ParentId INT NOT NULL REFERENCES dbo.FkParentsNotNull(Id) ON DELETE SET DEFAULT
                      );",
                expected_code: Some(1762),
            },
            // 7. Batch INSERT with FK + UNIQUE + composite PK + ON DELETE CASCADE
            DiffStep::ExecOk {
                label: "batch_insert_fk_unique_cpk_valid",
                sql: "INSERT INTO dbo.FkCascadeChild (K1, K2, ParentId, Code) VALUES
                        (1, 1, 1, N'A'),
                        (1, 2, 1, N'B'),
                        (2, 1, 2, N'C'),
                        (2, 2, 3, NULL);",
            },
            DiffStep::ExpectErr {
                label: "batch_insert_rejects_intra_batch_unique_dup",
                sql: "INSERT INTO dbo.FkCascadeChild (K1, K2, ParentId, Code) VALUES
                        (3, 1, 1, N'X'),
                        (3, 2, 1, N'X');",
            },
            DiffStep::ExpectErr {
                label: "batch_insert_rejects_intra_batch_cpk_dup",
                sql: "INSERT INTO dbo.FkCascadeChild (K1, K2, ParentId, Code) VALUES
                        (4, 1, 1, N'Y1'),
                        (4, 1, 1, N'Y2');",
            },
            DiffStep::ExpectErrCode {
                label: "batch_insert_rejects_missing_fk_parent_547",
                sql: "INSERT INTO dbo.FkCascadeChild (K1, K2, ParentId, Code) VALUES
                        (5, 1, 1, N'Z1'),
                        (5, 2, 999, N'Z2');",
                expected_code: Some(547),
            },
            DiffStep::ExecOk {
                label: "fk_on_delete_cascade_multi_parent",
                sql: "DELETE FROM dbo.FkCascadeParent WHERE Id IN (1, 2);",
            },
            DiffStep::Query {
                label: "fk_verify_cascade_remaining_rows",
                sql: "SELECT K1, K2, ParentId, Code FROM dbo.FkCascadeChild ORDER BY K1, K2;",
                ordered: true,
            },
            // 8. Composite FK ON DELETE SET DEFAULT + ON UPDATE SET DEFAULT
            DiffStep::ExecOk {
                label: "fk_composite_on_delete_and_update_set_default",
                sql: "DELETE FROM dbo.FkCompParent WHERE A = 1 AND B = 10;
                      UPDATE dbo.FkCompParent SET B = 25 WHERE A = 2 AND B = 20;",
            },
            DiffStep::Query {
                label: "fk_composite_verify_set_default_values",
                sql: "SELECT Id, PA, PB FROM dbo.FkCompChild ORDER BY Id;",
                ordered: true,
            },
            // 9. Self-referencing FK in a single multi-row batch INSERT
            DiffStep::ExecOk {
                label: "fk_self_referencing_batch_insert_valid",
                sql: "INSERT INTO dbo.FkSelfOrg (Id, MgrId) VALUES (1, NULL), (2, 1), (3, 2);",
            },
            DiffStep::ExpectErrCode {
                label: "fk_self_referencing_batch_insert_missing_parent_547",
                sql: "INSERT INTO dbo.FkSelfOrg (Id, MgrId) VALUES (4, 999);",
                expected_code: Some(547),
            },
            DiffStep::Query {
                label: "fk_self_referencing_verify_rows",
                sql: "SELECT Id, MgrId FROM dbo.FkSelfOrg ORDER BY Id;",
                ordered: true,
            },
            // 10. UNIQUE single-NULL semantics + case/trailing-space canonicalization in batch INSERT
            DiffStep::ExpectErrCode {
                label: "unique_batch_rejects_two_nulls_2627",
                sql: "INSERT INTO dbo.UqNullTest (Id, Tag) VALUES (1, NULL), (2, NULL);",
                expected_code: Some(2627),
            },
            DiffStep::ExecOk {
                label: "unique_batch_allows_single_null_and_value",
                sql: "INSERT INTO dbo.UqNullTest (Id, Tag) VALUES (1, NULL), (2, N'abc');",
            },
            DiffStep::ExpectErrCode {
                label: "unique_rejects_second_null_across_statements_2627",
                sql: "INSERT INTO dbo.UqNullTest (Id, Tag) VALUES (3, NULL);",
                expected_code: Some(2627),
            },
            DiffStep::ExpectErrCode {
                label: "unique_rejects_case_and_trailing_space_duplicate_2627",
                sql: "INSERT INTO dbo.UqNullTest (Id, Tag) VALUES (4, N'ABC   ');",
                expected_code: Some(2627),
            },
            // 11. ALTER TABLE ADD CONSTRAINT SET DEFAULT on NOT NULL without DEFAULT -> Error 1762
            DiffStep::ExpectErrCode {
                label: "fk_alter_table_set_default_notnull_no_default_1762",
                sql: "ALTER TABLE dbo.FkAlterChild ADD CONSTRAINT FK_AlterNoDef FOREIGN KEY (ParentId) REFERENCES dbo.FkParentsNotNull(Id) ON DELETE SET DEFAULT;",
                expected_code: Some(1762),
            },
            // 12. Tombstone DELETE + re-insert reused PK/UNIQUE + UPDATE surviving row
            DiffStep::ExecOk {
                label: "tombstone_delete_reinsert_and_update",
                sql: "DELETE FROM dbo.TombstoneItems WHERE Id IN (1, 2);
                      INSERT INTO dbo.TombstoneItems VALUES (1, N'k1', N'reinserted'), (4, N'k4', N'fresh');
                      UPDATE dbo.TombstoneItems SET Payload = N'updated' WHERE Id = 3;",
            },
            DiffStep::Query {
                label: "tombstone_verify_surviving_and_reinserted_rows",
                sql: "SELECT Id, Code, Payload FROM dbo.TombstoneItems ORDER BY Id;",
                ordered: true,
            },
        ],
    }
}

fn view_columns_metadata_parity() -> DiffSuite {
    DiffSuite {
        name: "view_columns_metadata_parity",
        category: "Catalog & Metadata",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.VcCustomers (
                Id INT NOT NULL PRIMARY KEY,
                Name NVARCHAR(50) NOT NULL,
                Email VARCHAR(100) NULL
            );
            CREATE TABLE dbo.VcOrders (
                OrderId BIGINT NOT NULL PRIMARY KEY,
                CustomerId INT NOT NULL,
                Amount DECIMAL(12, 2) NOT NULL,
                CreatedAt DATETIME2 NULL,
                IsPaid BIT NOT NULL
            );",
            "CREATE VIEW dbo.vVcSimple AS SELECT Id, Name, Email FROM dbo.VcCustomers;",
            "CREATE VIEW dbo.vVcWildcard AS SELECT * FROM dbo.VcCustomers;",
            "CREATE VIEW dbo.vVcLeftJoin AS
             SELECT c.Id, c.Name, o.OrderId, o.Amount, o.IsPaid, o.CreatedAt
             FROM dbo.VcCustomers c
             LEFT JOIN dbo.VcOrders o ON o.CustomerId = c.Id;",
            "CREATE VIEW dbo.vVcExpr AS
             SELECT
                 Id,
                 Id + 1 AS NextId,
                 CAST(Id AS NVARCHAR(20)) AS IdText,
                 ISNULL(Email, 'none') AS SafeEmail,
                 COALESCE(Email, Name) AS Contact,
                 UPPER(Name) AS UpperName,
                 COUNT(*) AS Cnt,
                 CASE WHEN Id > 0 THEN 1 ELSE 0 END AS Flag
             FROM dbo.VcCustomers
             GROUP BY Id, Name, Email;",
            "CREATE VIEW dbo.vVcNested AS
             SELECT Id, Name, Amount FROM dbo.vVcLeftJoin;",
            "CREATE VIEW dbo.vVcUnion AS
             SELECT Id, Name AS Label FROM dbo.VcCustomers
             UNION ALL
             SELECT CAST(OrderId AS INT), CAST(OrderId AS VARCHAR(20)) FROM dbo.VcOrders;",
            "CREATE VIEW dbo.vVcCte AS
             WITH cte AS (SELECT Id, Name, Email FROM dbo.VcCustomers)
             SELECT Id, Name, Email FROM cte;",
        ],
        steps: &[
            DiffStep::Query {
                label: "sys_columns_simple_view",
                sql: "SELECT c.column_id, c.name, t.name AS type_name, c.precision, c.scale, c.is_nullable
                      FROM sys.columns c
                      JOIN sys.types t ON c.system_type_id = t.system_type_id AND t.user_type_id = t.system_type_id
                      WHERE c.object_id = OBJECT_ID('dbo.vVcSimple')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_columns_wildcard_view",
                sql: "SELECT c.column_id, c.name, t.name AS type_name, c.is_nullable
                      FROM sys.columns c
                      JOIN sys.types t ON c.system_type_id = t.system_type_id AND t.user_type_id = t.system_type_id
                      WHERE c.object_id = OBJECT_ID('dbo.vVcWildcard')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_columns_left_join_nullability",
                sql: "SELECT c.column_id, c.name, t.name AS type_name, c.precision, c.scale, c.is_nullable
                      FROM sys.columns c
                      JOIN sys.types t ON c.system_type_id = t.system_type_id AND t.user_type_id = t.system_type_id
                      WHERE c.object_id = OBJECT_ID('dbo.vVcLeftJoin')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_columns_expr_view",
                sql: "SELECT c.column_id, c.name, t.name AS type_name, c.is_nullable
                      FROM sys.columns c
                      JOIN sys.types t ON c.system_type_id = t.system_type_id AND t.user_type_id = t.system_type_id
                      WHERE c.object_id = OBJECT_ID('dbo.vVcExpr')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_columns_nested_view",
                sql: "SELECT c.column_id, c.name, t.name AS type_name, c.precision, c.scale, c.is_nullable
                      FROM sys.columns c
                      JOIN sys.types t ON c.system_type_id = t.system_type_id AND t.user_type_id = t.system_type_id
                      WHERE c.object_id = OBJECT_ID('dbo.vVcNested')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_columns_union_view",
                sql: "SELECT c.column_id, c.name, t.name AS type_name, c.is_nullable
                      FROM sys.columns c
                      JOIN sys.types t ON c.system_type_id = t.system_type_id AND t.user_type_id = t.system_type_id
                      WHERE c.object_id = OBJECT_ID('dbo.vVcUnion')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_columns_cte_view",
                sql: "SELECT c.column_id, c.name, t.name AS type_name, c.is_nullable
                      FROM sys.columns c
                      JOIN sys.types t ON c.system_type_id = t.system_type_id AND t.user_type_id = t.system_type_id
                      WHERE c.object_id = OBJECT_ID('dbo.vVcCte')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "sys_all_columns_includes_view",
                sql: "SELECT c.column_id, c.name, c.is_nullable
                      FROM sys.all_columns c
                      WHERE c.object_id = OBJECT_ID('dbo.vVcNested')
                      ORDER BY c.column_id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "information_schema_columns_views",
                sql: "SELECT TABLE_NAME, ORDINAL_POSITION, COLUMN_NAME, DATA_TYPE, IS_NULLABLE, CHARACTER_MAXIMUM_LENGTH, NUMERIC_PRECISION, NUMERIC_SCALE
                      FROM INFORMATION_SCHEMA.COLUMNS
                      WHERE TABLE_NAME LIKE 'vVc%'
                      ORDER BY TABLE_NAME, ORDINAL_POSITION;",
                ordered: true,
            },
        ],
    }
}

fn fn_listextendedproperty_parity() -> DiffSuite {
    DiffSuite {
        name: "fn_listextendedproperty_parity",
        category: "Catalog & Metadata",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.ExtItems (Id INT PRIMARY KEY, Name NVARCHAR(50));",
            "EXEC sp_addextendedproperty @name=N'MS_Description', @value=N'DB desc';",
            "EXEC sp_addextendedproperty @name=N'MS_Description', @value=N'Table desc', @level0type=N'SCHEMA', @level0name=N'dbo', @level1type=N'TABLE', @level1name=N'ExtItems';",
            "EXEC sp_addextendedproperty @name=N'MS_Description', @value=N'Col desc', @level0type=N'SCHEMA', @level0name=N'dbo', @level1type=N'TABLE', @level1name=N'ExtItems', @level2type=N'COLUMN', @level2name=N'Name';",
        ],
        steps: &[
            DiffStep::Query {
                label: "fn_listextprop_database_defaults",
                sql: "SELECT objtype, objname, name, CAST(value AS NVARCHAR(200)) AS val
                      FROM fn_listextendedproperty(default, default, default, default, default, default, default);",
                ordered: true,
            },
            DiffStep::Query {
                label: "fn_listextprop_table_level",
                sql: "SELECT objtype, objname, name, CAST(value AS NVARCHAR(200)) AS val
                      FROM fn_listextendedproperty(NULL, 'SCHEMA', 'dbo', 'TABLE', NULL, NULL, NULL);",
                ordered: true,
            },
            DiffStep::Query {
                label: "fn_listextprop_column_level",
                sql: "SELECT objtype, objname, name, CAST(value AS NVARCHAR(200)) AS val
                      FROM fn_listextendedproperty('MS_Description', 'SCHEMA', 'dbo', 'TABLE', 'ExtItems', 'COLUMN', default);",
                ordered: true,
            },
            DiffStep::Query {
                label: "fn_listextprop_empty_filter",
                sql: "SELECT objtype, objname, name, CAST(value AS NVARCHAR(200)) AS val
                      FROM fn_listextendedproperty('NoSuchProp', 'SCHEMA', 'dbo', 'TABLE', 'ExtItems', NULL, NULL);",
                ordered: true,
            },
        ],
    }
}

fn alias_hides_table_name_parity() -> DiffSuite {
    DiffSuite {
        name: "alias_hides_table_name_parity",
        category: "Core SQL & Joins",
        min_sql_version: 15,
        setup_batches: &[
            "CREATE TABLE dbo.AhDept (Id INT PRIMARY KEY, Name VARCHAR(20) NOT NULL);
             CREATE TABLE dbo.AhEmp (Id INT PRIMARY KEY, DeptId INT NOT NULL, Salary INT NOT NULL);
             INSERT INTO dbo.AhDept VALUES (1, 'Engineering'), (2, 'Sales'), (3, 'Marketing');
             INSERT INTO dbo.AhEmp VALUES (1, 1, 100), (2, 1, 90), (3, 2, 80), (4, 2, 85), (5, 3, 70);",
        ],
        steps: &[
            DiffStep::Query {
                label: "alias_hides_name_scalar_subquery",
                sql: "SELECT Id FROM AhEmp
                      WHERE Salary > (SELECT AVG(e2.Salary) FROM AhEmp e2 WHERE e2.DeptId = AhEmp.DeptId)
                      ORDER BY Id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "alias_hides_name_exists",
                sql: "SELECT Id FROM AhEmp
                      WHERE EXISTS (SELECT 1 FROM AhEmp e2 WHERE e2.DeptId = AhEmp.DeptId AND e2.Salary > AhEmp.Salary)
                      ORDER BY Id;",
                ordered: true,
            },
            DiffStep::Query {
                label: "alias_hides_name_join_inside_subquery",
                sql: "SELECT Id, (SELECT COUNT(*) FROM AhEmp e2 JOIN AhDept d ON d.Id = e2.DeptId WHERE d.Id = AhEmp.DeptId) AS Peers
                      FROM AhEmp ORDER BY Id;",
                ordered: true,
            },
        ],
    }
}
