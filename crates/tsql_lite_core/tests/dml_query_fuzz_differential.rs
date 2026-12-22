//! Broad, seeded combinatorial differential harness comparing `tsql-lite` against live
//! SQL Server across 12 categories:
//!   UPDATE, DELETE, MERGE, INSERT, SUBQUERY, RELATIONAL, WINDOWS, CTE,
//!   TYPES_EXPR, TRANSACTIONS, SCHEMA_DDL, PROC_TRIGGER.
//!
//! Tracks exact error numbers, `@@ROWCOUNT`, full table/child/history/trigger-log snapshots,
//! index-hint lookups, and deduplicated bug signatures with one concrete repro per signature.
//!
//! Run locally against a SQL Server container:
//! ```bash
//! SQLSERVER_HOST=127.0.0.1 SQLSERVER_PORT=1433 SQLSERVER_USER=sa SQLSERVER_PASSWORD='Password123!' \
//!   SQLSERVER_FUZZ_CASES=600 SQLSERVER_FUZZ_REPORT_ONLY=1 \
//!   cargo test -p tsql-lite-core --test dml_query_fuzz_differential -- --ignored --nocapture
//! ```

#[allow(dead_code)]
#[path = "sqlserver_diff/harness.rs"]
mod harness;

use std::collections::BTreeMap;

use harness::{
    connect_sqlserver, run_sqlserver_batch_detailed, run_tsql_lite_batch_detailed, BatchError,
    DiffValue, LiveSqlServerConfig,
};
use tsql_lite_core::Engine;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

#[derive(Debug, Clone)]
struct SnapshotQuery {
    label: String,
    sql: String,
    ordered: bool,
}

#[derive(Debug, Clone)]
struct FuzzCase {
    category: &'static str,
    label: &'static str,
    setup_sql: String,
    action_sql: String,
    snapshots: Vec<SnapshotQuery>,
    ordered_action: bool,
}

#[derive(Debug, Clone)]
struct CaseFailure {
    id: usize,
    category: &'static str,
    label: &'static str,
    stage: &'static str,
    detail: String,
    sql: String,
}

const ALL_CATEGORIES: [&str; 16] = [
    "UPDATE",
    "DELETE",
    "MERGE",
    "INSERT",
    "SUBQUERY",
    "RELATIONAL",
    "WINDOWS",
    "CTE",
    "TYPES_EXPR",
    "TX",
    "SCHEMA_DDL",
    "PROC_TRG",
    "PROCEDURAL",
    "COLL_TYPES",
    "SET_OPTS",
    "RANDOM_AST",
];

fn fmt_val(v: &DiffValue) -> String {
    match v {
        DiffValue::Null => "NULL".to_string(),
        DiffValue::Bool(b) => format!("Bit({b})"),
        DiffValue::Int(i) => format!("Int({i})"),
        DiffValue::Float(f) => format!("Float({f:.6})"),
        DiffValue::Decimal(s) => format!("Dec({s})"),
        DiffValue::Str(s) => format!("Str({s:?})"),
        DiffValue::Bytes(b) => format!("Bytes({}B)", b.len()),
        DiffValue::Date(s) => format!("Date({s})"),
        DiffValue::Time(s) => format!("Time({s})"),
        DiffValue::DateTime(s) => format!("DT({s})"),
        DiffValue::Uuid(s) => format!("Uuid({s})"),
    }
}

fn fmt_rows(rows: &[Vec<DiffValue>]) -> String {
    let mut out = String::from("[");
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('(');
        for (j, cell) in row.iter().enumerate() {
            if j > 0 {
                out.push_str(", ");
            }
            out.push_str(&fmt_val(cell));
        }
        out.push(')');
    }
    out.push(']');
    out
}

fn rows_equal(ss: &[Vec<DiffValue>], tl: &[Vec<DiffValue>], ordered: bool) -> bool {
    if ss.len() != tl.len() {
        return false;
    }
    let vals_eq = |a: &DiffValue, b: &DiffValue| -> bool {
        match (a, b) {
            (DiffValue::Float(x), DiffValue::Float(y)) => (x - y).abs() < 1e-6,
            (DiffValue::Int(x), DiffValue::Float(y)) => ((*x as f64) - y).abs() < 1e-6,
            (DiffValue::Float(x), DiffValue::Int(y)) => (x - (*y as f64)).abs() < 1e-6,
            (DiffValue::Decimal(x), DiffValue::Decimal(y)) => x == y,
            (DiffValue::Int(x), DiffValue::Decimal(y)) => y == &x.to_string(),
            (DiffValue::Decimal(x), DiffValue::Int(y)) => x == &y.to_string(),
            (DiffValue::Decimal(x), DiffValue::Float(y)) => {
                x.parse::<f64>().is_ok_and(|f| (f - y).abs() < 1e-6)
            }
            (DiffValue::Float(x), DiffValue::Decimal(y)) => {
                y.parse::<f64>().is_ok_and(|f| (x - f).abs() < 1e-6)
            }
            _ => a == b,
        }
    };
    let row_eq = |ra: &[DiffValue], rb: &[DiffValue]| -> bool {
        ra.len() == rb.len() && ra.iter().zip(rb.iter()).all(|(a, b)| vals_eq(a, b))
    };
    if ordered {
        ss.iter().zip(tl.iter()).all(|(a, b)| row_eq(a, b))
    } else {
        let mut used = vec![false; tl.len()];
        for sr in ss {
            let Some(pos) = (0..tl.len()).find(|&j| !used[j] && row_eq(sr, &tl[j])) else {
                return false;
            };
            used[pos] = true;
        }
        true
    }
}

fn gen_update_case(rng: &mut Rng) -> FuzzCase {
    let variant = *rng.pick(&[
        "ok",
        "check_row2",
        "unique_row2",
        "null_row2",
        "view_check_vs_table_check",
        "unique_swap",
        "from_join",
        "top_update",
        "output_into",
        "composite_pk_swap",
    ]);
    let fk_action = *rng.pick(&["NONE", "NO ACTION", "CASCADE", "SET NULL", "SET DEFAULT"]);
    let has_b_no_action = fk_action != "NONE" && rng.bool();

    let mut setup = String::from(
        "CREATE TABLE dbo.P (
             Id INT PRIMARY KEY,
             Code VARCHAR(20) NOT NULL UNIQUE,
             Val INT NOT NULL CHECK (Val > 0),
             Tag VARCHAR(20) NULL
         );
         CREATE NONCLUSTERED INDEX IX_P_Code ON dbo.P (Code);
         CREATE UNIQUE INDEX UX_P_Tag ON dbo.P (Tag) WHERE Tag IS NOT NULL;
         EXEC('CREATE VIEW dbo.V_P AS SELECT Id, Code, Val, Tag FROM dbo.P WHERE Val > 0 WITH CHECK OPTION');
         INSERT INTO dbo.P VALUES (1, 'A', 10, 't1'), (2, 'B', 20, 't2'), (3, 'C', 30, NULL);\n",
    );
    if variant == "from_join" {
        setup.push_str(
            "CREATE TABLE dbo.Delta (PId INT PRIMARY KEY, AddVal INT NOT NULL);
             INSERT INTO dbo.Delta VALUES (1, 5), (2, 7);\n",
        );
    }
    if variant == "composite_pk_swap" {
        setup = "CREATE TABLE dbo.P (A INT NOT NULL, B INT NOT NULL, Val INT NOT NULL, PRIMARY KEY (A, B));
                 INSERT INTO dbo.P VALUES (1, 1, 10), (1, 2, 20);\n"
            .to_string();
    } else if fk_action != "NONE" {
        let col_ddl = match fk_action {
            "SET NULL" => "ParentId INT NULL",
            "SET DEFAULT" => "ParentId INT NOT NULL DEFAULT 3",
            _ => "ParentId INT NOT NULL",
        };
        let on_upd = if fk_action == "NO ACTION" {
            String::new()
        } else {
            format!(" ON UPDATE {fk_action}")
        };
        setup.push_str(&format!(
            "CREATE TABLE dbo.CA ({col_ddl} REFERENCES dbo.P(Id){on_upd});
             INSERT INTO dbo.CA VALUES (1);\n"
        ));
        if has_b_no_action {
            setup.push_str(
                "CREATE TABLE dbo.CB (ParentId INT NOT NULL REFERENCES dbo.P(Id));
                 INSERT INTO dbo.CB VALUES (2);\n",
            );
        }
    }

    let action_sql = match variant {
        "ok" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.P SET Id = CASE WHEN Id = 1 THEN 101 ELSE Id END, Val = Val + 1 WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "check_row2" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.P SET Id = CASE WHEN Id = 1 THEN 101 ELSE Id END, Val = CASE WHEN Id = 2 THEN -5 ELSE Val + 5 END WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "unique_row2" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.P SET Id = CASE WHEN Id = 1 THEN 101 ELSE Id END, Code = CASE WHEN Id = 1 THEN 'Z' ELSE 'C' END WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "null_row2" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.P SET Code = CASE WHEN Id = 1 THEN 'Z' ELSE NULL END WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "view_check_vs_table_check" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.V_P SET Val = CASE WHEN Id = 1 THEN -9 ELSE Val + 1 END WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "unique_swap" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.P SET Code = CASE WHEN Id = 1 THEN 'B' WHEN Id = 2 THEN 'A' ELSE Code END WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "from_join" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE p SET p.Val = p.Val + d.AddVal FROM dbo.P p INNER JOIN dbo.Delta d ON d.PId = p.Id; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "top_update" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE TOP (1) dbo.P SET Val = Val + 100 WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "output_into" => "CREATE TABLE dbo.OutT (OldVal INT, NewVal INT); DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.P SET Val = Val + 3 OUTPUT deleted.Val, inserted.Val INTO dbo.OutT WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.OutT);".to_string(),
        _ => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY UPDATE dbo.P SET B = CASE WHEN B = 1 THEN 2 ELSE 1 END; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
    };

    let mut snapshots = if variant == "composite_pk_swap" {
        vec![SnapshotQuery {
            label: "P".into(),
            sql: "SELECT A, B, Val FROM dbo.P ORDER BY A, B;".into(),
            ordered: true,
        }]
    } else if variant == "top_update" {
        // TOP without ORDER BY picks an arbitrary row; compare aggregate total only.
        vec![SnapshotQuery {
            label: "P_sum".into(),
            sql: "SELECT COUNT(*), SUM(Val) FROM dbo.P;".into(),
            ordered: true,
        }]
    } else {
        vec![
            SnapshotQuery {
                label: "P".into(),
                sql: "SELECT Id, Code, Val, Tag FROM dbo.P ORDER BY Id;".into(),
                ordered: true,
            },
            SnapshotQuery {
                label: "IX_P_Code_A".into(),
                sql: "SELECT COUNT(*) FROM dbo.P WITH (INDEX(IX_P_Code)) WHERE Code = 'A';".into(),
                ordered: true,
            },
        ]
    };
    if variant != "composite_pk_swap" && fk_action != "NONE" && variant != "top_update" {
        snapshots.push(SnapshotQuery {
            label: "CA".into(),
            sql: "SELECT ParentId FROM dbo.CA ORDER BY ParentId;".into(),
            ordered: true,
        });
    }

    FuzzCase {
        category: "UPDATE",
        label: variant,
        setup_sql: setup,
        action_sql,
        snapshots,
        ordered_action: true,
    }
}

fn gen_delete_case(rng: &mut Rng) -> FuzzCase {
    let variant = *rng.pick(&[
        "plain",
        "temporal_fk_fail",
        "two_fk_cascade_blocked",
        "self_fk_all",
        "self_fk_parent_only",
        "delete_from_join",
        "output_into",
        "truncate_with_fk",
    ]);
    let setup = match variant {
        "temporal_fk_fail" | "two_fk_cascade_blocked" => {
            "CREATE TABLE dbo.P (
                 Id INT PRIMARY KEY,
                 Code VARCHAR(20) NOT NULL,
                 SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
                 SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
                 PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
             ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.PHist));
             CREATE TABLE dbo.CA (ParentId INT NOT NULL REFERENCES dbo.P(Id) ON DELETE CASCADE);
             CREATE TABLE dbo.CB (ParentId INT NOT NULL REFERENCES dbo.P(Id));
             INSERT INTO dbo.P (Id, Code) VALUES (1, 'A'), (2, 'B'), (3, 'C');
             INSERT INTO dbo.CA VALUES (1);
             INSERT INTO dbo.CB VALUES (2);"
                .to_string()
        }
        "self_fk_all" | "self_fk_parent_only" => {
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, ParentId INT NULL REFERENCES dbo.P(Id));
             INSERT INTO dbo.P VALUES (1, NULL), (2, 1), (3, 2);"
                .to_string()
        }
        "delete_from_join" => {
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Code VARCHAR(20) NOT NULL);
             CREATE TABLE dbo.ToDel (PId INT PRIMARY KEY);
             INSERT INTO dbo.P VALUES (1, 'A'), (2, 'B'), (3, 'C');
             INSERT INTO dbo.ToDel VALUES (1), (3);"
                .to_string()
        }
        "truncate_with_fk" => {
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY);
             CREATE TABLE dbo.C (PId INT REFERENCES dbo.P(Id));
             INSERT INTO dbo.P VALUES (1);"
                .to_string()
        }
        _ => {
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Code VARCHAR(20) NOT NULL);
             CREATE NONCLUSTERED INDEX IX_P_Code ON dbo.P (Code);
             INSERT INTO dbo.P VALUES (1, 'A'), (2, 'B'), (3, 'C');"
                .to_string()
        }
    };

    let action_sql = match variant {
        "temporal_fk_fail" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY DELETE FROM dbo.P WHERE Id = 2; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.PHist);".to_string(),
        "two_fk_cascade_blocked" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY DELETE FROM dbo.P WHERE Id IN (1, 2); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.CA), (SELECT COUNT(*) FROM dbo.PHist);".to_string(),
        "self_fk_all" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY DELETE FROM dbo.P; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "self_fk_parent_only" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY DELETE FROM dbo.P WHERE Id = 1; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "delete_from_join" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY DELETE p FROM dbo.P p INNER JOIN dbo.ToDel k ON k.PId = p.Id; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "output_into" => "CREATE TABLE dbo.OutT (Id INT); DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY DELETE FROM dbo.P OUTPUT deleted.Id INTO dbo.OutT WHERE Id IN (1, 3); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.OutT);".to_string(),
        "truncate_with_fk" => "DECLARE @err INT = 0; BEGIN TRY TRUNCATE TABLE dbo.P; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        _ => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY DELETE FROM dbo.P WHERE Id = 2; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
    };

    FuzzCase {
        category: "DELETE",
        label: variant,
        setup_sql: setup,
        action_sql,
        snapshots: vec![SnapshotQuery {
            label: "P".into(),
            sql: "SELECT Id FROM dbo.P ORDER BY Id;".into(),
            ordered: true,
        }],
        ordered_action: true,
    }
}

fn gen_merge_case(rng: &mut Rng) -> FuzzCase {
    let variant = *rng.pick(&[
        "ok_no_output",
        "ok_with_triggers",
        "dup_source_8672",
        "when_matched_and_cond",
        "uq_constraint_and_idx",
        "cascade_plus_uq_fail",
        "self_fk_child_first",
        "self_fk_bad",
        "output_action_counts",
    ]);
    let setup = match variant {
        "ok_with_triggers" => "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Val INT NOT NULL);
             CREATE TABLE dbo.Log (Evt VARCHAR(10) NOT NULL, RowId INT NOT NULL);
             INSERT INTO dbo.P VALUES (1, 10), (2, 20), (3, 30);
             EXEC('CREATE TRIGGER dbo.tI ON dbo.P AFTER INSERT AS INSERT INTO dbo.Log SELECT ''I'', Id FROM INSERTED');
             EXEC('CREATE TRIGGER dbo.tU ON dbo.P AFTER UPDATE AS INSERT INTO dbo.Log SELECT ''U'', Id FROM INSERTED');
             EXEC('CREATE TRIGGER dbo.tD ON dbo.P AFTER DELETE AS INSERT INTO dbo.Log SELECT ''D'', Id FROM DELETED');".to_string(),
        "uq_constraint_and_idx" => "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Code VARCHAR(20) NOT NULL UNIQUE, INDEX IX_C UNIQUE (Code));
             INSERT INTO dbo.P VALUES (1, 'A'), (2, 'B');".to_string(),
        "cascade_plus_uq_fail" => "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Code VARCHAR(20) NOT NULL UNIQUE);
             CREATE TABLE dbo.CA (PId INT NOT NULL REFERENCES dbo.P(Id) ON UPDATE CASCADE ON DELETE CASCADE);
             INSERT INTO dbo.P VALUES (1, 'A'), (2, 'B'), (3, 'C');
             INSERT INTO dbo.CA VALUES (1), (3);".to_string(),
        "self_fk_child_first" | "self_fk_bad" => "CREATE TABLE dbo.P (Id INT PRIMARY KEY, ParentId INT NULL REFERENCES dbo.P(Id));
             INSERT INTO dbo.P VALUES (1, NULL);".to_string(),
        _ => "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Val INT NOT NULL CHECK (Val > 0));
             CREATE NONCLUSTERED INDEX IX_P_Val ON dbo.P (Val);
             INSERT INTO dbo.P VALUES (1, 10), (2, 20), (3, 30);".to_string(),
    };

    let action_sql = match variant {
        "ok_no_output" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (1, 11), (4, 44)) s(Id, Val) ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.Val = s.Val WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (s.Id, s.Val) WHEN NOT MATCHED BY SOURCE AND t.Id = 3 THEN DELETE; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.P WITH (INDEX(IX_P_Val)) WHERE Val = 11);".to_string(),
        "ok_with_triggers" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (1, 11), (4, 44)) s(Id, Val) ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.Val = s.Val WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (s.Id, s.Val) WHEN NOT MATCHED BY SOURCE AND t.Id = 3 THEN DELETE; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.Log);".to_string(),
        "dup_source_8672" => "DECLARE @err INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (1, 11), (1, 12)) s(Id, Val) ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.Val = s.Val; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        "when_matched_and_cond" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (1, 100), (2, 200)) s(Id, Val) ON t.Id = s.Id WHEN MATCHED AND t.Id = 1 THEN UPDATE SET t.Val = s.Val WHEN MATCHED AND t.Id = 2 THEN DELETE; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "uq_constraint_and_idx" => "DECLARE @err INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (3, 'A')) s(Id, Code) ON t.Id = s.Id WHEN NOT MATCHED THEN INSERT (Id, Code) VALUES (s.Id, s.Code); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        "cascade_plus_uq_fail" => "DECLARE @err INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (1, 100, 'A'), (2, 2, 'A')) s(OId, NId, Code) ON t.Id = s.OId WHEN MATCHED THEN UPDATE SET t.Id = s.NId, t.Code = s.Code WHEN NOT MATCHED BY SOURCE THEN DELETE; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, (SELECT COUNT(*) FROM dbo.CA WHERE PId IN (1, 3));".to_string(),
        "self_fk_child_first" => "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (3, 2), (2, 1)) s(Id, ParentId) ON t.Id = s.Id WHEN NOT MATCHED THEN INSERT (Id, ParentId) VALUES (s.Id, s.ParentId); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc;".to_string(),
        "self_fk_bad" => "DECLARE @err INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (2, 999)) s(Id, ParentId) ON t.Id = s.Id WHEN NOT MATCHED THEN INSERT (Id, ParentId) VALUES (s.Id, s.ParentId); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        _ => "CREATE TABLE dbo.ActLog (Act VARCHAR(10)); DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY MERGE dbo.P t USING (VALUES (1, 11), (4, 44)) s(Id, Val) ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.Val = s.Val WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (s.Id, s.Val) WHEN NOT MATCHED BY SOURCE AND t.Id = 3 THEN DELETE OUTPUT $action INTO dbo.ActLog; SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.ActLog);".to_string(),
    };

    FuzzCase {
        category: "MERGE",
        label: variant,
        setup_sql: setup,
        action_sql,
        snapshots: vec![SnapshotQuery {
            label: "P_cnt".into(),
            sql: "SELECT COUNT(*) FROM dbo.P;".into(),
            ordered: true,
        }],
        ordered_action: true,
    }
}

fn gen_insert_case(rng: &mut Rng) -> FuzzCase {
    let variant = *rng.pick(&[
        "self_fk_child_first",
        "self_fk_bad",
        "composite_uq_null",
        "filtered_idx",
        "truncation_err",
        "div_zero",
        "arith_overflow",
        "identity_default",
        "insert_select_computed",
    ]);
    let (setup, action_sql) = match variant {
        "self_fk_child_first" => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, ParentId INT NULL REFERENCES dbo.P(Id)); INSERT INTO dbo.P VALUES (1, NULL);".to_string(),
            "DECLARE @err INT = 0, @rc INT = 0; BEGIN TRY INSERT INTO dbo.P VALUES (3, 2), (2, 1); SET @rc = @@ROWCOUNT; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, @rc, (SELECT COUNT(*) FROM dbo.P);".to_string(),
        ),
        "self_fk_bad" => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, ParentId INT NULL REFERENCES dbo.P(Id));".to_string(),
            "DECLARE @err INT = 0; BEGIN TRY INSERT INTO dbo.P VALUES (2, 999); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, (SELECT COUNT(*) FROM dbo.P);".to_string(),
        ),
        "composite_uq_null" => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, A INT NULL, B INT NULL, UNIQUE (A, B)); INSERT INTO dbo.P VALUES (1, 10, NULL), (2, 20, NULL);".to_string(),
            "DECLARE @err INT = 0; BEGIN TRY INSERT INTO dbo.P VALUES (3, 10, NULL); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, (SELECT COUNT(*) FROM dbo.P);".to_string(),
        ),
        "filtered_idx" => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Tag VARCHAR(10) NULL, INDEX UX UNIQUE (Tag) WHERE Tag IS NOT NULL); INSERT INTO dbo.P VALUES (1, NULL), (2, NULL), (3, 'x');".to_string(),
            "DECLARE @err INT = 0; BEGIN TRY INSERT INTO dbo.P VALUES (4, 'x'); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        ),
        "truncation_err" => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, Name VARCHAR(3) NOT NULL);".to_string(),
            "DECLARE @err INT = 0; BEGIN TRY INSERT INTO dbo.P VALUES (1, 'TOOLONG'); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        ),
        "div_zero" => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, V INT);".to_string(),
            "DECLARE @err INT = 0; BEGIN TRY INSERT INTO dbo.P VALUES (1, 10 / 0); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        ),
        "arith_overflow" => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, V TINYINT);".to_string(),
            "DECLARE @err INT = 0; BEGIN TRY INSERT INTO dbo.P VALUES (1, CAST(300 AS TINYINT)); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;".to_string(),
        ),
        "identity_default" => (
            "CREATE TABLE dbo.P (Id INT IDENTITY(10, 5) PRIMARY KEY, Tag VARCHAR(10) NOT NULL DEFAULT 'def');".to_string(),
            "INSERT INTO dbo.P DEFAULT VALUES; INSERT INTO dbo.P (Tag) VALUES ('x'); SELECT Id, Tag, CAST(SCOPE_IDENTITY() AS INT) FROM dbo.P ORDER BY Id;".to_string(),
        ),
        _ => (
            "CREATE TABLE dbo.P (Id INT PRIMARY KEY, A INT NOT NULL, B AS (A * 2) PERSISTED);".to_string(),
            "INSERT INTO dbo.P (Id, A) SELECT v.Id, v.A FROM (VALUES (1, 5), (2, 8)) v(Id, A); SELECT Id, A, B FROM dbo.P ORDER BY Id;".to_string(),
        ),
    };

    FuzzCase {
        category: "INSERT",
        label: variant,
        setup_sql: setup,
        action_sql,
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_subquery_case(rng: &mut Rng) -> FuzzCase {
    let setup = "
        CREATE TABLE dbo.A (Id INT PRIMARY KEY, K INT NULL, V INT NULL);
        CREATE TABLE dbo.B (Id INT PRIMARY KEY, K INT NULL, V INT NULL);
        INSERT INTO dbo.A VALUES (1, 10, 100), (2, 20, NULL), (3, NULL, 300), (4, 10, 400);
        INSERT INTO dbo.B VALUES (1, 10, 50), (2, 20, 60), (3, NULL, 70);
    "
    .to_string();
    let cases: [(&str, &str); 11] = [
        ("exists_union", "SELECT a.Id, CASE WHEN EXISTS (SELECT 1 WHERE 1=0 UNION SELECT 1 WHERE a.K = 20) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("in_union", "SELECT a.Id, CASE WHEN 20 IN (SELECT 99 UNION SELECT a.K) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("having_no_from", "SELECT a.Id, (SELECT 1 HAVING a.K = 10) FROM dbo.A a ORDER BY a.Id;"),
        ("not_in_with_null", "SELECT a.Id, CASE WHEN a.K NOT IN (SELECT b.K FROM dbo.B b) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("not_in_no_null", "SELECT a.Id, CASE WHEN a.K NOT IN (SELECT b.K FROM dbo.B b WHERE b.K IS NOT NULL) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("in_empty", "SELECT a.Id, CASE WHEN a.K IN (SELECT b.K FROM dbo.B b WHERE 1=0) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("not_in_empty", "SELECT a.Id, CASE WHEN a.K NOT IN (SELECT b.K FROM dbo.B b WHERE 1=0) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("exists_intersect", "SELECT a.Id, CASE WHEN EXISTS (SELECT 1 FROM dbo.B b WHERE b.K = a.K INTERSECT SELECT 1 FROM dbo.B b2 WHERE b2.V > 55) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("exists_except", "SELECT a.Id, CASE WHEN EXISTS (SELECT 1 FROM dbo.B b WHERE b.K = a.K EXCEPT SELECT 1 FROM dbo.B b2 WHERE b2.V = 60) THEN 1 ELSE 0 END FROM dbo.A a ORDER BY a.Id;"),
        ("scalar_newid", "SELECT COUNT(DISTINCT G), COUNT(*) FROM (SELECT (SELECT NEWID()) AS G FROM dbo.A) x;"),
        ("scalar_multi_col_err", "SELECT (SELECT 1, 2);"),
    ];
    let (label, sql) = *rng.pick(&cases);
    FuzzCase {
        category: "SUBQUERY",
        label,
        setup_sql: setup,
        action_sql: sql.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_relational_case(rng: &mut Rng) -> FuzzCase {
    let setup = "
        CREATE TABLE dbo.L (Id INT PRIMARY KEY, Grp VARCHAR(10) NULL, Amt INT NULL, Flag BIT NULL);
        CREATE TABLE dbo.R (Id INT PRIMARY KEY, LId INT NULL, Amt INT NULL);
        INSERT INTO dbo.L VALUES (1, 'X', 10, 1), (2, 'X', 10, 0), (3, 'Y', NULL, 1), (4, NULL, 40, NULL);
        INSERT INTO dbo.R VALUES (10, 1, 100), (11, 1, 200), (12, 2, NULL), (13, 99, 50);
    "
    .to_string();
    let cases: [(&str, &str, bool); 11] = [
        ("group_distinct_agg", "SELECT COALESCE(l.Grp, 'NONE') AS G, COUNT(DISTINCT l.Amt), SUM(DISTINCT l.Amt), COUNT(*) FROM dbo.L l GROUP BY COALESCE(l.Grp, 'NONE') ORDER BY G;", true),
        ("left_join_on_filter", "SELECT l.Id, r.Id FROM dbo.L l LEFT JOIN dbo.R r ON l.Id = r.LId AND r.Amt > 150 ORDER BY l.Id, r.Id;", true),
        ("full_outer_join", "SELECT l.Id, r.Id FROM dbo.L l FULL OUTER JOIN dbo.R r ON l.Id = r.LId ORDER BY COALESCE(l.Id, 999), COALESCE(r.Id, 999);", true),
        ("outer_apply_top", "SELECT l.Id, a.TopAmt FROM dbo.L l OUTER APPLY (SELECT TOP 1 r.Amt AS TopAmt FROM dbo.R r WHERE r.LId = l.Id ORDER BY r.Id DESC) a ORDER BY l.Id;", true),
        ("cross_apply", "SELECT l.Id, a.Amt FROM dbo.L l CROSS APPLY (SELECT r.Amt FROM dbo.R r WHERE r.LId = l.Id) a ORDER BY l.Id, a.Amt;", true),
        ("order_by_coalesce_grp", "SELECT l.Grp, COUNT(*) FROM dbo.L l GROUP BY l.Grp HAVING SUM(l.Amt) > 15 ORDER BY COALESCE(l.Grp, 'ZZZ');", true),
        ("rollup", "SELECT COALESCE(Grp, 'ALL'), SUM(Amt) FROM dbo.L WHERE Grp IS NOT NULL GROUP BY ROLLUP(Grp);", false),
        ("grouping_sets", "SELECT Grp, Flag, COUNT(*) FROM dbo.L GROUP BY GROUPING SETS ((Grp), (Flag), ());", false),
        ("intersect_null", "SELECT Amt FROM dbo.L INTERSECT SELECT Amt FROM dbo.R ORDER BY Amt;", true),
        ("except_null", "SELECT Amt FROM dbo.L EXCEPT SELECT Amt FROM dbo.R ORDER BY Amt;", true),
        ("string_agg", "SELECT Grp, STRING_AGG(CAST(Id AS VARCHAR(10)), ',') WITHIN GROUP (ORDER BY Id) FROM dbo.L GROUP BY Grp ORDER BY COALESCE(Grp, 'ZZZ');", true),
    ];
    let (label, sql, ordered) = *rng.pick(&cases);
    FuzzCase {
        category: "RELATIONAL",
        label,
        setup_sql: setup,
        action_sql: sql.to_string(),
        snapshots: Vec::new(),
        ordered_action: ordered,
    }
}

fn gen_windows_case(rng: &mut Rng) -> FuzzCase {
    let setup = "
        CREATE TABLE dbo.W (Id INT PRIMARY KEY, Grp VARCHAR(10) NULL, Val INT NULL);
        INSERT INTO dbo.W VALUES (1, 'A', 10), (2, 'A', 10), (3, 'A', 30), (4, 'B', NULL), (5, 'B', 5), (6, 'B', 15);
    "
    .to_string();
    let cases: [(&str, &str); 8] = [
        ("rn_rank_dense", "SELECT Id, ROW_NUMBER() OVER (PARTITION BY Grp ORDER BY Val, Id), RANK() OVER (PARTITION BY Grp ORDER BY Val), DENSE_RANK() OVER (PARTITION BY Grp ORDER BY Val) FROM dbo.W ORDER BY Id;"),
        ("lag_lead_default", "SELECT Id, LAG(Val, 1, -1) OVER (PARTITION BY Grp ORDER BY Id), LEAD(Val, 1, -2) OVER (PARTITION BY Grp ORDER BY Id) FROM dbo.W ORDER BY Id;"),
        ("sum_rows_between", "SELECT Id, SUM(Val) OVER (PARTITION BY Grp ORDER BY Id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM dbo.W ORDER BY Id;"),
        ("sum_unbounded_running", "SELECT Id, SUM(Val) OVER (PARTITION BY Grp ORDER BY Id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM dbo.W ORDER BY Id;"),
        ("first_last_value", "SELECT Id, FIRST_VALUE(Val) OVER (PARTITION BY Grp ORDER BY Id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING), LAST_VALUE(Val) OVER (PARTITION BY Grp ORDER BY Id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM dbo.W ORDER BY Id;"),
        ("ntile", "SELECT Id, NTILE(2) OVER (ORDER BY Id) FROM dbo.W ORDER BY Id;"),
        ("top_with_ties", "SELECT TOP (2) WITH TIES Id, Val FROM dbo.W ORDER BY COALESCE(Val, -1);"),
        ("offset_fetch", "SELECT Id, Val FROM dbo.W ORDER BY Id OFFSET 2 ROWS FETCH NEXT 3 ROWS ONLY;"),
    ];
    let (label, sql) = *rng.pick(&cases);
    FuzzCase {
        category: "WINDOWS",
        label,
        setup_sql: setup,
        action_sql: sql.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_cte_case(rng: &mut Rng) -> FuzzCase {
    let setup = "
        CREATE TABLE dbo.N (Id INT PRIMARY KEY, ParentId INT NULL, Val INT NOT NULL);
        INSERT INTO dbo.N VALUES (1, NULL, 10), (2, 1, 20), (3, 1, 30), (4, 2, 40);
    "
    .to_string();
    let cases: [(&str, &str); 6] = [
        ("recursive_seq", "WITH Seq AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM Seq WHERE n < 5) SELECT n FROM Seq ORDER BY n;"),
        ("recursive_tree", "WITH Tree AS (SELECT Id, ParentId, 0 AS Lvl FROM dbo.N WHERE ParentId IS NULL UNION ALL SELECT c.Id, c.ParentId, t.Lvl + 1 FROM dbo.N c INNER JOIN Tree t ON c.ParentId = t.Id) SELECT Id, Lvl FROM Tree ORDER BY Id;"),
        ("chained_cte", "WITH A AS (SELECT Id, Val FROM dbo.N WHERE Val >= 20), B AS (SELECT Id, Val * 2 AS V2 FROM A) SELECT Id, V2 FROM B ORDER BY Id;"),
        ("cte_self_join", "WITH A AS (SELECT Id, Val FROM dbo.N) SELECT x.Id, y.Id FROM A x INNER JOIN A y ON x.Val + 10 = y.Val ORDER BY x.Id, y.Id;"),
        ("cte_update", "WITH T AS (SELECT Id, Val FROM dbo.N WHERE Id IN (2, 4)) UPDATE T SET Val = Val + 1; SELECT Id, Val FROM dbo.N ORDER BY Id;"),
        ("cte_delete", "WITH T AS (SELECT Id FROM dbo.N WHERE Id >= 3) DELETE FROM T; SELECT Id FROM dbo.N ORDER BY Id;"),
    ];
    let (label, sql) = *rng.pick(&cases);
    FuzzCase {
        category: "CTE",
        label,
        setup_sql: setup,
        action_sql: sql.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_types_expr_case(rng: &mut Rng) -> FuzzCase {
    let cases: [(&str, &str); 10] = [
        ("int_vs_dec_div", "SELECT 5 / 2, CAST(5 AS DECIMAL(10,2)) / 2, 5.0 / 2;"),
        ("char_ansi_pad_eq", "CREATE TABLE dbo.S (C CHAR(5), V VARCHAR(5)); INSERT INTO dbo.S VALUES ('ab', 'ab'); SELECT CASE WHEN C = V THEN 1 ELSE 0 END, LEN(C), DATALENGTH(C) FROM dbo.S;"),
        ("round_edges", "SELECT ROUND(123.456, 2), ROUND(123.456, 2, 1), ROUND(123.456, 2, NULL), ROUND(CAST(250 AS TINYINT), -2);"),
        ("coalesce_iif_types", "DECLARE @err INT = 0; BEGIN TRY SELECT COALESCE(CAST(NULL AS INT), 'abc'); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err, IIF(1=1, 'yes', 'no');"),
        ("like_classes", "SELECT CASE WHEN 'b' LIKE '[a-c]' THEN 1 ELSE 0 END, CASE WHEN 'z' LIKE '[^a-c]' THEN 1 ELSE 0 END, CASE WHEN '50%' LIKE '50!%' ESCAPE '!' THEN 1 ELSE 0 END;"),
        ("patindex_replace_trim", "SELECT PATINDEX('%[0-9]%', 'abc42def'), REPLACE('AbCaBc', 'abc', 'X'), TRIM('xy' FROM 'xyxabcyx'), TRIM(TRIM(' ' FROM '  hi  '));"),
        ("datename_parts", "SELECT DATENAME(hour, CAST('2024-05-06 07:08:09.123' AS DATETIME2)), DATENAME(minute, CAST('2024-05-06 07:08:09.123' AS DATETIME2)), DATENAME(second, CAST('2024-05-06 07:08:09.123' AS DATETIME2)), DATENAME(millisecond, CAST('2024-05-06 07:08:09.123' AS DATETIME2));"),
        ("try_cast_err_529", "DECLARE @err INT = 0; BEGIN TRY SELECT TRY_CAST(GETDATE() AS INT); END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH; SELECT @err;"),
        ("null_eq_ops", "SELECT CASE WHEN NULL = NULL THEN 1 ELSE 0 END, CASE WHEN NULL <> 1 THEN 1 ELSE 0 END, CASE WHEN NULL IS DISTINCT FROM 1 THEN 1 ELSE 0 END;"),
        ("date_arith", "SELECT DATEDIFF(day, CAST('2024-01-01' AS DATE), CAST('2024-03-01' AS DATE)), CONVERT(VARCHAR(10), DATEADD(month, 1, CAST('2024-01-31' AS DATE)), 120);"),
    ];
    let (label, sql) = *rng.pick(&cases);
    // Skip IS DISTINCT FROM on SQL Server 2019 (added in 2022)
    let (label, sql) = if label == "null_eq_ops" {
        ("null_eq_ops", "SELECT CASE WHEN NULL = NULL THEN 1 ELSE 0 END, CASE WHEN NULL <> 1 THEN 1 ELSE 0 END, CASE WHEN NULL IS NULL THEN 1 ELSE 0 END;")
    } else {
        (label, sql)
    };
    FuzzCase {
        category: "TYPES_EXPR",
        label,
        setup_sql: "SELECT 1;".to_string(),
        action_sql: sql.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_tx_case(rng: &mut Rng) -> FuzzCase {
    let setup = "CREATE TABLE dbo.T (Id INT PRIMARY KEY, Val INT NOT NULL CHECK (Val > 0)); INSERT INTO dbo.T VALUES (1, 10);".to_string();
    let cases: [(&str, &str); 6] = [
        ("savepoint_rollback", "BEGIN TRAN; INSERT INTO dbo.T VALUES (2, 20); SAVE TRAN sp1; INSERT INTO dbo.T VALUES (3, 30); ROLLBACK TRAN sp1; COMMIT; SELECT Id FROM dbo.T ORDER BY Id;"),
        ("table_var_survives_rollback", "DECLARE @tv TABLE (Id INT); BEGIN TRAN; INSERT INTO @tv VALUES (99); INSERT INTO dbo.T VALUES (2, 20); ROLLBACK; SELECT (SELECT COUNT(*) FROM @tv), (SELECT COUNT(*) FROM dbo.T);"),
        ("nested_trancount", "DECLARE @t1 INT, @t2 INT, @t3 INT; BEGIN TRAN; SET @t1 = @@TRANCOUNT; BEGIN TRAN; SET @t2 = @@TRANCOUNT; COMMIT; SET @t3 = @@TRANCOUNT; COMMIT; SELECT @t1, @t2, @t3, @@TRANCOUNT;"),
        ("xact_abort_off_check", "SET XACT_ABORT OFF; BEGIN TRAN; INSERT INTO dbo.T VALUES (2, 20); BEGIN TRY INSERT INTO dbo.T VALUES (3, -1); END TRY BEGIN CATCH END CATCH; DECLARE @xs INT = XACT_STATE(); COMMIT; SELECT @xs, (SELECT COUNT(*) FROM dbo.T);"),
        ("xact_abort_on_check", "SET XACT_ABORT ON; BEGIN TRAN; INSERT INTO dbo.T VALUES (2, 20); BEGIN TRY INSERT INTO dbo.T VALUES (3, -1); END TRY BEGIN CATCH END CATCH; DECLARE @xs INT = XACT_STATE(); IF @xs <> 0 ROLLBACK; SET XACT_ABORT OFF; SELECT @xs, (SELECT COUNT(*) FROM dbo.T);"),
        ("try_catch_error_number", "DECLARE @e INT = 0; BEGIN TRY INSERT INTO dbo.T VALUES (1, 10); END TRY BEGIN CATCH SET @e = ERROR_NUMBER(); END CATCH; SELECT @e;"),
    ];
    let (label, sql) = *rng.pick(&cases);
    FuzzCase {
        category: "TX",
        label,
        setup_sql: setup,
        action_sql: sql.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_schema_ddl_case(rng: &mut Rng) -> FuzzCase {
    let cases: [(&str, &str, &str); 6] = [
        ("schemabinding_drop_3729", "CREATE TABLE dbo.T (Id INT PRIMARY KEY); EXEC('CREATE VIEW dbo.V_T WITH SCHEMABINDING AS SELECT Id FROM dbo.T');", "DECLARE @e INT = 0; BEGIN TRY DROP TABLE dbo.T; END TRY BEGIN CATCH SET @e = ERROR_NUMBER(); END CATCH; SELECT @e;"),
        ("object_id_types", "CREATE TABLE dbo.T (Id INT); EXEC('CREATE VIEW dbo.V_T AS SELECT Id FROM dbo.T'); EXEC('CREATE FUNCTION dbo.F_Sc() RETURNS INT AS BEGIN RETURN 1 END'); EXEC('CREATE FUNCTION dbo.F_If() RETURNS TABLE AS RETURN (SELECT 1 AS X)');", "SELECT CASE WHEN OBJECT_ID('dbo.T','U') IS NOT NULL THEN 1 ELSE 0 END, CASE WHEN OBJECT_ID('dbo.V_T','V') IS NOT NULL THEN 1 ELSE 0 END, CASE WHEN OBJECT_ID('dbo.F_Sc','FN') IS NOT NULL THEN 1 ELSE 0 END, CASE WHEN OBJECT_ID('dbo.F_If','FN') IS NULL THEN 1 ELSE 0 END, CASE WHEN OBJECT_ID('dbo.F_If','IF') IS NOT NULL THEN 1 ELSE 0 END;"),
        ("alter_add_default_not_null", "CREATE TABLE dbo.T (Id INT PRIMARY KEY); INSERT INTO dbo.T VALUES (1);", "ALTER TABLE dbo.T ADD Flag INT NOT NULL DEFAULT 7; EXEC('SELECT Id, Flag FROM dbo.T');"),
        ("alter_drop_constraint", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT CONSTRAINT CK_T CHECK (V > 0));", "ALTER TABLE dbo.T DROP CONSTRAINT CK_T; INSERT INTO dbo.T VALUES (1, -5); SELECT V FROM dbo.T;"),
        ("select_into_temp", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT); INSERT INTO dbo.T VALUES (1, 10), (2, 20);", "SELECT Id, V * 2 AS V2 INTO #Tmp FROM dbo.T; SELECT Id, V2 FROM #Tmp ORDER BY Id;"),
        ("computed_col_compile_271", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, A INT NOT NULL, B AS (A * 2));", "DECLARE @e INT = 0; BEGIN TRY EXEC('CREATE PROCEDURE dbo.p_bad AS INSERT INTO dbo.T (Id, A, B) VALUES (1, 2, 4)'); END TRY BEGIN CATCH SET @e = ERROR_NUMBER(); END CATCH; SELECT @e;"),
    ];
    let (label, setup, action) = *rng.pick(&cases);
    FuzzCase {
        category: "SCHEMA_DDL",
        label,
        setup_sql: setup.to_string(),
        action_sql: action.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_proc_trg_case(rng: &mut Rng) -> FuzzCase {
    let cases: [(&str, &str, &str); 6] = [
        ("proc_output_and_return", "EXEC('CREATE PROCEDURE dbo.p1 @x INT, @y INT OUTPUT AS BEGIN SET @y = @x * 3; RETURN 7; END');", "DECLARE @out INT = 0, @ret INT = 0; EXEC @ret = dbo.p1 @x = 5, @y = @out OUTPUT; SELECT @ret, @out;"),
        ("sp_executesql_params", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT); INSERT INTO dbo.T VALUES (1, 10), (2, 20);", "DECLARE @out INT = 0; EXEC sp_executesql N'SELECT @o = SUM(V) FROM dbo.T WHERE Id >= @minId', N'@minId INT, @o INT OUTPUT', @minId = 1, @o = @out OUTPUT; SELECT @out;"),
        ("after_insert_trg_rowcount", "CREATE TABLE dbo.T (Id INT PRIMARY KEY); CREATE TABLE dbo.Log (Id INT); EXEC('CREATE TRIGGER dbo.tI ON dbo.T AFTER INSERT AS INSERT INTO dbo.Log SELECT Id FROM INSERTED');", "INSERT INTO dbo.T VALUES (1), (2), (3); SELECT @@ROWCOUNT, (SELECT COUNT(*) FROM dbo.Log);"),
        ("after_update_trg_rowcount", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT); CREATE TABLE dbo.Log (Id INT); INSERT INTO dbo.T VALUES (1, 1), (2, 2); EXEC('CREATE TRIGGER dbo.tU ON dbo.T AFTER UPDATE AS INSERT INTO dbo.Log SELECT Id FROM INSERTED');", "UPDATE dbo.T SET V = V + 10; SELECT @@ROWCOUNT, (SELECT COUNT(*) FROM dbo.Log);"),
        ("after_delete_trg_rowcount", "CREATE TABLE dbo.T (Id INT PRIMARY KEY); CREATE TABLE dbo.Log (Id INT); INSERT INTO dbo.T VALUES (1), (2), (3); EXEC('CREATE TRIGGER dbo.tD ON dbo.T AFTER DELETE AS INSERT INTO dbo.Log SELECT Id FROM DELETED');", "DELETE FROM dbo.T WHERE Id <= 2; SELECT @@ROWCOUNT, (SELECT COUNT(*) FROM dbo.Log);"),
        ("instead_of_insert_trg", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT); INSERT INTO dbo.T VALUES (1, 10); EXEC('CREATE TRIGGER dbo.tIO ON dbo.T INSTEAD OF INSERT AS INSERT INTO dbo.T SELECT Id, V + 100 FROM INSERTED');", "INSERT INTO dbo.T VALUES (2, 5); SELECT Id, V FROM dbo.T ORDER BY Id;"),
    ];
    let (label, setup, action) = *rng.pick(&cases);
    FuzzCase {
        category: "PROC_TRG",
        label,
        setup_sql: setup.to_string(),
        action_sql: action.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_procedural_case(rng: &mut Rng) -> FuzzCase {
    let cases: [(&str, &str, &str); 7] = [
        ("while_break_continue", "SELECT 1;", "DECLARE @i INT = 0, @sum INT = 0; WHILE @i < 10 BEGIN SET @i = @i + 1; IF @i % 2 = 0 CONTINUE; IF @i > 7 BREAK; SET @sum = @sum + @i; END; SELECT @i, @sum;"),
        ("cursor_fetch_sum", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT); INSERT INTO dbo.T VALUES (1, 10), (2, 25), (3, 5);", "DECLARE @v INT, @tot INT = 0; DECLARE c CURSOR FOR SELECT V FROM dbo.T ORDER BY Id; OPEN c; FETCH NEXT FROM c INTO @v; WHILE @@FETCH_STATUS = 0 BEGIN SET @tot = @tot + @v; FETCH NEXT FROM c INTO @v; END; CLOSE c; DEALLOCATE c; SELECT @tot;"),
        ("nested_try_catch_throw", "SELECT 1;", "DECLARE @e INT = 0; BEGIN TRY BEGIN TRY RAISERROR('boom', 16, 1); END TRY BEGIN CATCH THROW; END CATCH; END TRY BEGIN CATCH SET @e = ERROR_NUMBER(); END CATCH; SELECT @e;"),
        ("insert_exec_proc", "CREATE TABLE dbo.R (A INT, B VARCHAR(10)); EXEC('CREATE PROCEDURE dbo.p_gen AS SELECT 1, ''x'' UNION ALL SELECT 2, ''y''');", "INSERT INTO dbo.R (A, B) EXEC dbo.p_gen; SELECT A, B FROM dbo.R ORDER BY A;"),
        ("nested_dynamic_sql", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT); INSERT INTO dbo.T VALUES (1, 7), (2, 9);", "DECLARE @out INT = 0; EXEC sp_executesql N'DECLARE @inner INT = 0; EXEC sp_executesql N''SELECT @r = SUM(V) FROM dbo.T'', N''@r INT OUTPUT'', @r = @inner OUTPUT; SET @o = @inner * 2;', N'@o INT OUTPUT', @o = @out OUTPUT; SELECT @out;"),
        ("raiserror_state_severity", "SELECT 1;", "DECLARE @e INT = 0, @sev INT = 0, @st INT = 0; BEGIN TRY RAISERROR('msg', 14, 3); END TRY BEGIN CATCH SELECT @e = ERROR_NUMBER(), @sev = ERROR_SEVERITY(), @st = ERROR_STATE(); END CATCH; SELECT @e, @sev, @st;"),
        ("throw_custom_code", "SELECT 1;", "DECLARE @e INT = 0; BEGIN TRY THROW 51234, 'custom', 2; END TRY BEGIN CATCH SET @e = ERROR_NUMBER(); END CATCH; SELECT @e;"),
    ];
    let (label, setup, action) = *rng.pick(&cases);
    FuzzCase {
        category: "PROCEDURAL",
        label,
        setup_sql: setup.to_string(),
        action_sql: action.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_coll_types_case(rng: &mut Rng) -> FuzzCase {
    let cases: [(&str, &str, &str); 9] = [
        ("decimal_scale_arith", "SELECT 1;", "SELECT CAST(1.25 AS DECIMAL(10,2)) * CAST(2.500 AS DECIMAL(10,3)), CAST(10 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2));"),
        ("money_arith", "SELECT 1;", "SELECT CAST(12.34 AS MONEY) + CAST(0.66 AS MONEY), CAST(10.00 AS MONEY) / 4;"),
        ("varbinary_eq_hex", "SELECT 1;", "SELECT CASE WHEN CAST(0x0102 AS VARBINARY(4)) = 0x0102 THEN 1 ELSE 0 END, DATALENGTH(0x010203);"),
        ("guid_roundtrip", "SELECT 1;", "SELECT CAST(CAST('11111111-2222-3333-4444-555555555555' AS UNIQUEIDENTIFIER) AS VARCHAR(36));"),
        ("json_value_modify", "SELECT 1;", "SELECT JSON_VALUE('{\"a\":{\"b\":42}}', '$.a.b'), JSON_MODIFY('{\"a\":1}', '$.b', 2);"),
        ("openjson_kv", "SELECT 1;", "SELECT [key], [value] FROM OPENJSON('{\"x\":10,\"y\":20}') ORDER BY [key];"),
        ("xml_value_exist", "SELECT 1;", "DECLARE @x XML = '<root><item id=\"7\">hi</item></root>'; SELECT @x.value('(/root/item/@id)[1]', 'INT'), @x.exist('/root/item');"),
        ("collate_cs_vs_ci", "CREATE TABLE dbo.S (V VARCHAR(10)); INSERT INTO dbo.S VALUES ('Abc'), ('abc'), ('XYZ');", "SELECT CASE WHEN 'Abc' COLLATE Latin1_General_CS_AS = 'abc' COLLATE Latin1_General_CS_AS THEN 1 ELSE 0 END, CASE WHEN 'Abc' COLLATE Latin1_General_CI_AS = 'abc' COLLATE Latin1_General_CI_AS THEN 1 ELSE 0 END;"),
        ("time_smalldatetime", "SELECT 1;", "SELECT DATEDIFF(minute, CAST('08:15:00' AS TIME), CAST('09:45:00' AS TIME)), CONVERT(VARCHAR(16), CAST('2024-06-07 13:22:00' AS SMALLDATETIME), 120);"),
    ];
    let (label, setup, action) = *rng.pick(&cases);
    FuzzCase {
        category: "COLL_TYPES",
        label,
        setup_sql: setup.to_string(),
        action_sql: action.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_set_opts_case(rng: &mut Rng) -> FuzzCase {
    let cases: [(&str, &str, &str); 6] = [
        ("concat_null_off", "SELECT 1;", "SET CONCAT_NULL_YIELDS_NULL OFF; DECLARE @r VARCHAR(10) = 'a' + NULL + 'b'; SET CONCAT_NULL_YIELDS_NULL ON; SELECT @r;"),
        ("concat_null_on", "SELECT 1;", "SET CONCAT_NULL_YIELDS_NULL ON; SELECT 'a' + NULL + 'b';"),
        ("ansi_nulls_off_eq", "CREATE TABLE dbo.T (Id INT, V INT NULL); INSERT INTO dbo.T VALUES (1, NULL), (2, 1);", "SET ANSI_NULLS OFF; SELECT Id FROM dbo.T WHERE V = NULL; SET ANSI_NULLS ON;"),
        ("dateformat_dmy", "SELECT 1;", "SET DATEFORMAT dmy; DECLARE @d DATE = '05/08/2024'; SET DATEFORMAT mdy; SELECT MONTH(@d), DAY(@d);"),
        ("rowcount_limit_select", "CREATE TABLE dbo.T (Id INT PRIMARY KEY); INSERT INTO dbo.T VALUES (1), (2), (3), (4), (5);", "SET ROWCOUNT 2; SELECT Id FROM dbo.T ORDER BY Id; SET ROWCOUNT 0;"),
        ("rowcount_limit_update", "CREATE TABLE dbo.T (Id INT PRIMARY KEY, V INT); INSERT INTO dbo.T VALUES (1, 0), (2, 0), (3, 0), (4, 0);", "SET ROWCOUNT 2; UPDATE dbo.T SET V = 1; SET ROWCOUNT 0; SELECT COUNT(*) FROM dbo.T WHERE V = 1;"),
    ];
    let (label, setup, action) = *rng.pick(&cases);
    FuzzCase {
        category: "SET_OPTS",
        label,
        setup_sql: setup.to_string(),
        action_sql: action.to_string(),
        snapshots: Vec::new(),
        ordered_action: true,
    }
}

fn gen_rand_expr(rng: &mut Rng, depth: usize, cols: &[&str]) -> String {
    if depth == 0 {
        return match rng.usize(6) {
            0 => (*rng.pick(cols)).to_string(),
            1 => "0".to_string(),
            2 => "1".to_string(),
            3 => "5".to_string(),
            4 => "-3".to_string(),
            _ => "NULL".to_string(),
        };
    }
    match rng.usize(7) {
        0 => format!(
            "({} {} {})",
            gen_rand_expr(rng, depth - 1, cols),
            rng.pick(&["+", "-", "*"]),
            gen_rand_expr(rng, depth - 1, cols)
        ),
        1 => format!(
            "COALESCE({}, {}, {})",
            gen_rand_expr(rng, depth - 1, cols),
            gen_rand_expr(rng, depth - 1, cols),
            rng.pick(&["0", "1", "9"])
        ),
        2 => format!(
            "ISNULL({}, {})",
            gen_rand_expr(rng, depth - 1, cols),
            rng.pick(&["0", "7"])
        ),
        3 => format!(
            "NULLIF({}, {})",
            gen_rand_expr(rng, depth - 1, cols),
            rng.pick(&["0", "5"])
        ),
        4 => format!(
            "IIF({} > {}, {}, {})",
            gen_rand_expr(rng, depth - 1, cols),
            rng.pick(&["0", "3", "10"]),
            gen_rand_expr(rng, depth - 1, cols),
            gen_rand_expr(rng, depth - 1, cols)
        ),
        5 => format!(
            "CASE WHEN {} IS NULL THEN -1 WHEN {} >= 5 THEN 10 ELSE 2 END",
            gen_rand_expr(rng, depth - 1, cols),
            gen_rand_expr(rng, depth - 1, cols)
        ),
        _ => format!("ABS({})", gen_rand_expr(rng, depth - 1, cols)),
    }
}

fn gen_random_ast_case(rng: &mut Rng) -> FuzzCase {
    let setup = "
        CREATE TABLE dbo.T1 (Id INT PRIMARY KEY, K INT NULL, X INT NULL, Y INT NULL);
        CREATE TABLE dbo.T2 (Id INT PRIMARY KEY, K INT NULL, X INT NULL, Y INT NULL);
        CREATE TABLE dbo.T3 (Id INT PRIMARY KEY, K INT NULL, Z INT NULL);
        INSERT INTO dbo.T1 VALUES (1, 1, 5, 10), (2, 2, NULL, -3), (3, NULL, 0, 7), (4, 1, 8, NULL);
        INSERT INTO dbo.T2 VALUES (10, 1, 2, 4), (11, 2, NULL, 5), (12, 3, 9, NULL), (13, NULL, 1, 1);
        INSERT INTO dbo.T3 VALUES (20, 1, 100), (21, 2, NULL), (22, 4, 300);
    "
    .to_string();

    let join1 = *rng.pick(&["INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL OUTER JOIN"]);
    let join2 = *rng.pick(&["INNER JOIN", "LEFT JOIN"]);
    let use_t3 = rng.bool();
    let cols_2 = ["t1.X", "t1.Y", "t2.X", "t2.Y"];
    let cols_3 = ["t1.X", "t1.Y", "t2.X", "t2.Y", "t3.Z"];
    let cols: &[&str] = if use_t3 { &cols_3 } else { &cols_2 };

    let e1 = gen_rand_expr(rng, 2, cols);
    let e2 = gen_rand_expr(rng, 2, cols);
    let pred_col = *rng.pick(cols);
    let where_clause = match rng.usize(5) {
        0 => format!("WHERE {pred_col} IS NOT NULL"),
        1 => format!("WHERE {pred_col} IN (1, 5, 8, NULL)"),
        2 => format!("WHERE {pred_col} NOT IN (1, 2)"),
        3 => format!("WHERE {pred_col} BETWEEN -5 AND 10"),
        _ => String::new(),
    };
    let t3_sql = if use_t3 {
        format!("{join2} dbo.T3 t3 ON t3.K = t1.K")
    } else {
        String::new()
    };
    let action_sql = match rng.usize(3) {
        0 => format!(
            "SELECT t1.Id, t2.Id, {e1} AS E1, {e2} AS E2
             FROM dbo.T1 t1 {join1} dbo.T2 t2 ON t1.K = t2.K {t3_sql}
             {where_clause};"
        ),
        1 => format!(
            "SELECT COALESCE(t1.K, -1) AS G, COUNT(*) AS C, SUM({e1}) AS S
             FROM dbo.T1 t1 {join1} dbo.T2 t2 ON t1.K = t2.K {t3_sql}
             {where_clause}
             GROUP BY COALESCE(t1.K, -1);"
        ),
        _ => format!(
            "SELECT DISTINCT {e1} AS E1
             FROM dbo.T1 t1 {join1} dbo.T2 t2 ON t1.K = t2.K {t3_sql}
             {where_clause};"
        ),
    };

    FuzzCase {
        category: "RANDOM_AST",
        label: "composed_query",
        setup_sql: setup,
        action_sql,
        snapshots: Vec::new(),
        ordered_action: false,
    }
}

fn generate_case(id: usize, rng: &mut Rng) -> FuzzCase {
    match id % ALL_CATEGORIES.len() {
        0 => gen_update_case(rng),
        1 => gen_delete_case(rng),
        2 => gen_merge_case(rng),
        3 => gen_insert_case(rng),
        4 => gen_subquery_case(rng),
        5 => gen_relational_case(rng),
        6 => gen_windows_case(rng),
        7 => gen_cte_case(rng),
        8 => gen_types_expr_case(rng),
        9 => gen_tx_case(rng),
        10 => gen_schema_ddl_case(rng),
        11 => gen_proc_trg_case(rng),
        12 => gen_procedural_case(rng),
        13 => gen_coll_types_case(rng),
        14 => gen_set_opts_case(rng),
        _ => gen_random_ast_case(rng),
    }
}

fn fmt_err_opt(e: &Result<Vec<Vec<DiffValue>>, BatchError>) -> String {
    match e {
        Ok(rows) => format!("OK {}", fmt_rows(rows)),
        Err(be) => format!("ERR({:?}): {}", be.code, be.message),
    }
}

#[tokio::test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
async fn dml_query_combinatorial_differential_fuzz() {
    let seed: u64 = std::env::var("SQLSERVER_FUZZ_SEED")
        .ok()
        .and_then(|s| {
            let trimmed = s.trim();
            if let Some(hex) = trimmed.strip_prefix("0x") {
                u64::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse().ok()
            }
        })
        .unwrap_or(0x5EED_2026_0002);
    let num_cases: usize = std::env::var("SQLSERVER_FUZZ_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg).await.expect("connect to SQL Server");
    let db_name = format!("TSQL_Lite_Fuzz_{}", std::process::id());
    run_sqlserver_batch_detailed(
        &mut client,
        &format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END; CREATE DATABASE [{db_name}];"
        ),
    )
    .await
    .expect("create scratch DB");
    run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
        .await
        .expect("use scratch DB");

    let mut rng = Rng::new(seed);
    let mut passed_by_cat: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut failed_by_cat: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut sig_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut first_repro_by_sig: BTreeMap<String, CaseFailure> = BTreeMap::new();

    for case_id in 0..num_cases {
        let case = generate_case(case_id, &mut rng);

        let cleanup = "
            DECLARE @sql NVARCHAR(MAX) = N'';
            SELECT @sql = @sql + N'ALTER TABLE ' + QUOTENAME(OBJECT_SCHEMA_NAME(parent_object_id)) + N'.' + QUOTENAME(OBJECT_NAME(parent_object_id)) + N' DROP CONSTRAINT ' + QUOTENAME(name) + N';'
            FROM sys.foreign_keys;
            IF @sql <> N'' EXEC sp_executesql @sql;
            SET @sql = N'';
            SELECT @sql = @sql + N'DROP TRIGGER ' + QUOTENAME(OBJECT_SCHEMA_NAME(object_id)) + N'.' + QUOTENAME(name) + N';' FROM sys.triggers WHERE parent_class = 1;
            SELECT @sql = @sql + N'DROP PROCEDURE ' + QUOTENAME(SCHEMA_NAME(schema_id)) + N'.' + QUOTENAME(name) + N';' FROM sys.procedures;
            SELECT @sql = @sql + N'DROP VIEW ' + QUOTENAME(SCHEMA_NAME(schema_id)) + N'.' + QUOTENAME(name) + N';' FROM sys.views;
            SELECT @sql = @sql + N'DROP FUNCTION ' + QUOTENAME(SCHEMA_NAME(schema_id)) + N'.' + QUOTENAME(name) + N';' FROM sys.objects WHERE type IN ('FN','IF','TF');
            IF @sql <> N'' EXEC sp_executesql @sql;
            SET @sql = N'';
            SELECT @sql = @sql + N'ALTER TABLE ' + QUOTENAME(SCHEMA_NAME(schema_id)) + N'.' + QUOTENAME(name) + N' SET (SYSTEM_VERSIONING = OFF);'
            FROM sys.tables WHERE temporal_type = 2;
            IF @sql <> N'' EXEC sp_executesql @sql;
            SET @sql = N'';
            SELECT @sql = @sql + N'DROP TABLE ' + QUOTENAME(SCHEMA_NAME(schema_id)) + N'.' + QUOTENAME(name) + N';' FROM sys.tables;
            IF @sql <> N'' EXEC sp_executesql @sql;
        ";
        let _ = run_sqlserver_batch_detailed(
            &mut client,
            "IF @@TRANCOUNT > 0 ROLLBACK; SET XACT_ABORT OFF; SET CONCAT_NULL_YIELDS_NULL ON; SET ANSI_NULLS ON; SET DATEFORMAT mdy; SET ROWCOUNT 0; IF OBJECT_ID('tempdb..#Tmp') IS NOT NULL DROP TABLE #Tmp;",
        )
        .await;
        run_sqlserver_batch_detailed(&mut client, cleanup)
            .await
            .expect("cleanup scratch DB");

        let ss_setup = run_sqlserver_batch_detailed(&mut client, &case.setup_sql).await;
        let engine = Engine::new();
        let tl_setup = run_tsql_lite_batch_detailed(&engine, &case.setup_sql);
        if let Err(se) = &ss_setup {
            panic!(
                "Generator produced invalid SQL Server setup (seed=0x{seed:x}, case={case_id}, cat={}, label={}): {se}\nSQL:\n{}",
                case.category, case.label, case.setup_sql
            );
        }
        if let Err(te) = &tl_setup {
            *failed_by_cat.entry(case.category).or_default() += 1;
            let sig = format!("{}:{}:setup", case.category, case.label);
            *sig_counts.entry(sig.clone()).or_default() += 1;
            first_repro_by_sig.entry(sig).or_insert_with(|| CaseFailure {
                id: case_id,
                category: case.category,
                label: case.label,
                stage: "setup",
                detail: format!("SS=OK\nTL={te}"),
                sql: case.setup_sql,
            });
            continue;
        }

        let ss_act = run_sqlserver_batch_detailed(&mut client, &case.action_sql).await;
        let tl_act = run_tsql_lite_batch_detailed(&engine, &case.action_sql);
        let mut case_ok = true;
        match (&ss_act, &tl_act) {
            (Ok(sr), Ok(tr)) => {
                if !rows_equal(sr, tr, case.ordered_action) {
                    case_ok = false;
                    let sig = format!("{}:{}:action_rows", case.category, case.label);
                    *sig_counts.entry(sig.clone()).or_default() += 1;
                    first_repro_by_sig.entry(sig).or_insert_with(|| CaseFailure {
                        id: case_id,
                        category: case.category,
                        label: case.label,
                        stage: "action_rows",
                        detail: format!("SS={}\nTL={}", fmt_rows(sr), fmt_rows(tr)),
                        sql: format!("-- SETUP\n{}\n-- ACTION\n{}", case.setup_sql, case.action_sql),
                    });
                }
            }
            (Err(se), Err(te)) if se.code == te.code => {}
            _ => {
                case_ok = false;
                let sig = format!("{}:{}:action_outcome", case.category, case.label);
                *sig_counts.entry(sig.clone()).or_default() += 1;
                first_repro_by_sig.entry(sig).or_insert_with(|| CaseFailure {
                    id: case_id,
                    category: case.category,
                    label: case.label,
                    stage: "action_outcome",
                    detail: format!("SS={}\nTL={}", fmt_err_opt(&ss_act), fmt_err_opt(&tl_act)),
                    sql: format!("-- SETUP\n{}\n-- ACTION\n{}", case.setup_sql, case.action_sql),
                });
            }
        }

        if case_ok {
            for snap in &case.snapshots {
                let ss_s = run_sqlserver_batch_detailed(&mut client, &snap.sql).await;
                let tl_s = run_tsql_lite_batch_detailed(&engine, &snap.sql);
                match (&ss_s, &tl_s) {
                    (Ok(sr), Ok(tr)) if rows_equal(sr, tr, snap.ordered) => {}
                    _ => {
                        case_ok = false;
                        let sig = format!("{}:{}:snap:{}", case.category, case.label, snap.label);
                        *sig_counts.entry(sig.clone()).or_default() += 1;
                        first_repro_by_sig.entry(sig).or_insert_with(|| CaseFailure {
                            id: case_id,
                            category: case.category,
                            label: case.label,
                            stage: "snapshot",
                            detail: format!(
                                "[{}] SS={}\nTL={}",
                                snap.label,
                                fmt_err_opt(&ss_s),
                                fmt_err_opt(&tl_s)
                            ),
                            sql: format!(
                                "-- SETUP\n{}\n-- ACTION\n{}\n-- SNAP ({})\n{}",
                                case.setup_sql, case.action_sql, snap.label, snap.sql
                            ),
                        });
                        break;
                    }
                }
            }
        }

        if case_ok {
            *passed_by_cat.entry(case.category).or_default() += 1;
        } else {
            *failed_by_cat.entry(case.category).or_default() += 1;
        }
    }

    let _ = run_sqlserver_batch_detailed(
        &mut client,
        &format!(
            "USE master; IF @@TRANCOUNT > 0 ROLLBACK; ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}];"
        ),
    )
    .await;

    let total_passed: usize = passed_by_cat.values().sum();
    let total_failed: usize = failed_by_cat.values().sum();
    println!(
        "\n=== BROAD DIFFERENTIAL MATRIX (seed=0x{seed:x}, cases={num_cases}, unique_sigs={}) ===",
        sig_counts.len()
    );
    println!("TOTAL: pass={total_passed}, fail={total_failed}");
    for cat in ALL_CATEGORIES {
        let p = passed_by_cat.get(cat).copied().unwrap_or(0);
        let f = failed_by_cat.get(cat).copied().unwrap_or(0);
        println!("  {cat:<12} pass={p:>3}, fail={f:>3}");
    }
    if !sig_counts.is_empty() {
        println!("\n=== UNIQUE FAILURE SIGNATURES ({}) ===", sig_counts.len());
        for (sig, cnt) in &sig_counts {
            println!("  {sig:<48} x{cnt}");
        }
        println!("\n=== ONE REPRO PER SIGNATURE ===");
        for (sig, f) in &first_repro_by_sig {
            println!(
                "\n--- {sig} (case={}, cat={}, label={}, stage={}) ---\n{}\n{}",
                f.id, f.category, f.label, f.stage, f.detail, f.sql
            );
        }
    }
    if !report_only {
        assert_eq!(
            total_failed, 0,
            "{total_failed}/{num_cases} differential cases mismatched ({} unique signatures, seed=0x{seed:x})",
            sig_counts.len()
        );
    }
}

#[tokio::test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
async fn decimal_precision_and_scale_differential_matrix() {
    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg).await.expect("connect to SQL Server");
    let db_name = format!("TSQL_Lite_Dec_{}", std::process::id());
    run_sqlserver_batch_detailed(
        &mut client,
        &format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END; CREATE DATABASE [{db_name}];"
        ),
    )
    .await
    .expect("create scratch db");

    let cases: Vec<(&str, &str, &str)> = vec![
        ("div_10_2", "", "SELECT CAST(10 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)), CAST(SQL_VARIANT_PROPERTY(CAST(10 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(10 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)), 'Scale') AS INT);"),
        ("div_5_2", "", "SELECT CAST(1 AS DECIMAL(5,2)) / CAST(3 AS DECIMAL(5,2)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(5,2)) / CAST(3 AS DECIMAL(5,2)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(5,2)) / CAST(3 AS DECIMAL(5,2)), 'Scale') AS INT);"),
        ("div_1_0", "", "SELECT CAST(1 AS DECIMAL(1,0)) / CAST(3 AS DECIMAL(1,0)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(1,0)) / CAST(3 AS DECIMAL(1,0)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(1,0)) / CAST(3 AS DECIMAL(1,0)), 'Scale') AS INT);"),
        ("div_10_0", "", "SELECT CAST(1 AS DECIMAL(10,0)) / CAST(3 AS DECIMAL(10,0)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,0)) / CAST(3 AS DECIMAL(10,0)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,0)) / CAST(3 AS DECIMAL(10,0)), 'Scale') AS INT);"),
        ("div_10_4", "", "SELECT CAST(1 AS DECIMAL(10,4)) / CAST(3 AS DECIMAL(10,4)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,4)) / CAST(3 AS DECIMAL(10,4)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,4)) / CAST(3 AS DECIMAL(10,4)), 'Scale') AS INT);"),
        ("div_18_0", "", "SELECT CAST(1 AS DECIMAL(18,0)) / CAST(3 AS DECIMAL(18,0)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(18,0)) / CAST(3 AS DECIMAL(18,0)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(18,0)) / CAST(3 AS DECIMAL(18,0)), 'Scale') AS INT);"),
        ("div_28_10", "", "SELECT CAST(1 AS DECIMAL(28,10)) / CAST(3 AS DECIMAL(28,10)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(28,10)) / CAST(3 AS DECIMAL(28,10)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(28,10)) / CAST(3 AS DECIMAL(28,10)), 'Scale') AS INT);"),
        ("div_38_2_10_2", "", "SELECT CAST(2 AS DECIMAL(38,2)) / CAST(3 AS DECIMAL(10,2)), CAST(SQL_VARIANT_PROPERTY(CAST(2 AS DECIMAL(38,2)) / CAST(3 AS DECIMAL(10,2)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(2 AS DECIMAL(38,2)) / CAST(3 AS DECIMAL(10,2)), 'Scale') AS INT);"),
        ("div_38_37_38_0", "", "SELECT CAST(1 AS DECIMAL(38,37)) / CAST(3 AS DECIMAL(38,0)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,37)) / CAST(3 AS DECIMAL(38,0)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,37)) / CAST(3 AS DECIMAL(38,0)), 'Scale') AS INT);"),
        ("div_chain_3", "", "SELECT CAST(1 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)), 'Scale') AS INT);"),
        ("div_neg_trunc", "", "SELECT CAST(-2 AS DECIMAL(10,2)) / CAST(3 AS DECIMAL(10,2)), CAST(-2 AS DECIMAL(38,2)) / CAST(3 AS DECIMAL(10,2));"),
        ("mul_20_10", "", "SELECT CAST(1.2345678901 AS DECIMAL(20,10)) * CAST(1.2345678901 AS DECIMAL(20,10)), CAST(SQL_VARIANT_PROPERTY(CAST(1.2345678901 AS DECIMAL(20,10)) * CAST(1.2345678901 AS DECIMAL(20,10)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1.2345678901 AS DECIMAL(20,10)) * CAST(1.2345678901 AS DECIMAL(20,10)), 'Scale') AS INT);"),
        ("mul_20_10_huge", "", "SELECT CAST(1234567890.1234567890 AS DECIMAL(20,10)) * CAST(1234567890.1234567890 AS DECIMAL(20,10));"),
        ("mul_20_5", "", "SELECT CAST(1.25 AS DECIMAL(20,5)) * CAST(2.5 AS DECIMAL(20,5)), CAST(SQL_VARIANT_PROPERTY(CAST(1.25 AS DECIMAL(20,5)) * CAST(2.5 AS DECIMAL(20,5)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1.25 AS DECIMAL(20,5)) * CAST(2.5 AS DECIMAL(20,5)), 'Scale') AS INT);"),
        ("mul_30_2_15_2", "", "SELECT CAST(1.25 AS DECIMAL(30,2)) * CAST(2.50 AS DECIMAL(15,2)), CAST(SQL_VARIANT_PROPERTY(CAST(1.25 AS DECIMAL(30,2)) * CAST(2.50 AS DECIMAL(15,2)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1.25 AS DECIMAL(30,2)) * CAST(2.50 AS DECIMAL(15,2)), 'Scale') AS INT);"),
        ("mul_overflow_8115", "", "SELECT CAST(999999999999999999999999999999999999.00 AS DECIMAL(38,2)) * CAST(1000 AS DECIMAL(10,0));"),
        ("add_38_round", "", "SELECT CAST(1.6789 AS DECIMAL(38,4)) + CAST(1.0 AS DECIMAL(38,1)), CAST(SQL_VARIANT_PROPERTY(CAST(1.6789 AS DECIMAL(38,4)) + CAST(1.0 AS DECIMAL(38,1)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1.6789 AS DECIMAL(38,4)) + CAST(1.0 AS DECIMAL(38,1)), 'Scale') AS INT);"),
        ("add_38_30_38_0", "", "SELECT CAST(1 AS DECIMAL(38,30)) + CAST(1 AS DECIMAL(38,0)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,30)) + CAST(1 AS DECIMAL(38,0)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,30)) + CAST(1 AS DECIMAL(38,0)), 'Scale') AS INT);"),
        ("add_38_2_10_4", "", "SELECT CAST(1 AS DECIMAL(38,2)) + CAST(1 AS DECIMAL(10,4)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,2)) + CAST(1 AS DECIMAL(10,4)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,2)) + CAST(1 AS DECIMAL(10,4)), 'Scale') AS INT);"),
        ("add_38_10_30_10", "", "SELECT CAST(1 AS DECIMAL(38,10)) + CAST(1 AS DECIMAL(30,10)), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,10)) + CAST(1 AS DECIMAL(30,10)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(38,10)) + CAST(1 AS DECIMAL(30,10)), 'Scale') AS INT);"),
        ("div_int_lit_small", "", "SELECT CAST(1 AS DECIMAL(10,2)) / 3, CAST(1 AS DECIMAL(10,2)) / 999, CAST(1 AS DECIMAL(10,2)) / 1000, CAST(1 AS DECIMAL(10,2)) / 32768, CAST(1 AS DECIMAL(10,2)) / 100000;"),
        ("div_int_lit_neg", "", "SELECT CAST(1 AS DECIMAL(10,2)) / -3, CAST(1 AS DECIMAL(10,2)) / -1000, CAST(1 AS DECIMAL(10,2)) / -30000, CAST(1 AS DECIMAL(10,2)) / -32768;"),
        ("div_int_lit_props", "", "SELECT CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / 1000, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / 1000, 'Scale') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / -10000, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / -10000, 'Scale') AS INT);"),
        ("div_int_vars", "", "DECLARE @ti TINYINT = 3, @si SMALLINT = 3, @i INT = 3, @bi BIGINT = 3; SELECT CAST(1 AS DECIMAL(10,2)) / @ti, CAST(1 AS DECIMAL(10,2)) / @si, CAST(1 AS DECIMAL(10,2)) / @i, CAST(1 AS DECIMAL(10,2)) / @bi;"),
        ("div_int_var_props", "", "DECLARE @i INT = 3, @bi BIGINT = 3; SELECT CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / @i, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / @i, 'Scale') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / @bi, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / @bi, 'Scale') AS INT);"),
        ("div_dec_vars", "", "DECLARE @a DECIMAL(12,3) = 10.000, @b DECIMAL(14,4) = 3.0000; SELECT @a / @b, CAST(SQL_VARIANT_PROPERTY(@a / @b, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(@a / @b, 'Scale') AS INT);"),
        ("div_table_cols", "CREATE TABLE dbo.DecT (Id INT PRIMARY KEY, A DECIMAL(10,2) NOT NULL, B DECIMAL(10,2) NOT NULL, C DECIMAL(18,4) NOT NULL); INSERT INTO dbo.DecT VALUES (1, 10.00, 3.00, 7.0000);", "SELECT t.A / t.B, t.C / t.B, CAST(SQL_VARIANT_PROPERTY(t.A / t.B, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(t.A / t.B, 'Scale') AS INT) FROM dbo.DecT t;"),
        ("div_lit_5_2", "", "SELECT 5.0 / 2, 5.0 / 2.0, CAST(SQL_VARIANT_PROPERTY(0.1234, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(12.3400, 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(0.0, 'Precision') AS INT);"),
        ("div_bit_col", "", "SELECT CAST(1 AS DECIMAL(10,2)) / CAST(1 AS BIT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / CAST(1 AS BIT), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)) / CAST(1 AS BIT), 'Scale') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(12,4)) / CAST(1 AS BIT), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(12,4)) / CAST(1 AS BIT), 'Scale') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(18,3)) / CAST(1 AS BIT), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(18,3)) / CAST(1 AS BIT), 'Scale') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS BIT) / CAST(3 AS DECIMAL(10,2)), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS BIT) / CAST(3 AS DECIMAL(10,2)), 'Scale') AS INT);"),
        ("div_case_isnull_coalesce", "", "DECLARE @x DECIMAL(10,2) = NULL; SELECT ISNULL(@x, CAST(1 AS DECIMAL(6,2))) / CAST(3 AS DECIMAL(10,2)), COALESCE(@x, CAST(1 AS DECIMAL(10,2))) / CAST(3 AS DECIMAL(10,2)), IIF(1 = 1, CAST(1 AS DECIMAL(10,2)), CAST(2 AS DECIMAL(10,2))) / CAST(3 AS DECIMAL(10,2));"),
        ("div_having_group", "CREATE TABLE dbo.GrpD (G INT, V DECIMAL(10,2)); INSERT INTO dbo.GrpD VALUES (1, 10.00), (2, 20.00);", "SELECT G FROM dbo.GrpD GROUP BY G HAVING MIN(V) / CAST(3 AS DECIMAL(10,2)) > 0;"),
    ];

    let mut passed = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for (name, setup, sql) in &cases {
        let engine = Engine::new();
        let setup_full = format!(
            "USE [{db_name}];\nIF OBJECT_ID('dbo.DecT','U') IS NOT NULL DROP TABLE dbo.DecT;\nIF OBJECT_ID('dbo.GrpD','U') IS NOT NULL DROP TABLE dbo.GrpD;\n{setup}"
        );
        run_sqlserver_batch_detailed(&mut client, &setup_full)
            .await
            .expect("ss setup");
        if !setup.is_empty() {
            let _ = run_tsql_lite_batch_detailed(&engine, setup);
        }
        let ss = run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];\n{sql}")).await;
        let tl = run_tsql_lite_batch_detailed(&engine, sql);
        match (ss, tl) {
            (Ok(sr), Ok(tr)) => {
                if rows_equal(&sr, &tr, true) {
                    passed += 1;
                } else {
                    failures.push(format!("FAIL {name} VALUE:\n  SQL: {sql}\n  SS:  {sr:?}\n  TL:  {tr:?}"));
                }
            }
            (Err(se), Err(te)) => {
                if se.code == te.code {
                    passed += 1;
                } else {
                    failures.push(format!("FAIL {name} ERR_CODE:\n  SQL: {sql}\n  SS:  {se:?}\n  TL:  {te:?}"));
                }
            }
            (ss_r, tl_r) => {
                failures.push(format!("FAIL {name} OUTCOME:\n  SQL: {sql}\n  SS:  {ss_r:?}\n  TL:  {tl_r:?}"));
            }
        }
    }

    let _ = run_sqlserver_batch_detailed(
        &mut client,
        &format!("USE master; ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}];"),
    )
    .await;

    println!("\n=== DECIMAL PRECISION/SCALE DIFFERENTIAL MATRIX: {passed}/{} ===", cases.len());
    for f in &failures {
        println!("{f}");
    }
    assert!(
        failures.is_empty(),
        "{}/{} decimal precision cases failed:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
