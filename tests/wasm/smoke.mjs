import assert from "node:assert/strict";
import path from "node:path";
import { createRequire } from "node:module";

const pkgDir = process.argv[2];
if (!pkgDir) {
  console.error("usage: node tests/wasm/smoke.mjs <wasm-bindgen-out-dir>");
  process.exit(2);
}

const require = createRequire(import.meta.url);
const { TsqlLiteWasmDb } = require(path.resolve(pkgDir, "tsql_lite_wasm.js"));

const t0 = performance.now();
let passed = 0;
function test(name, fn) {
  fn();
  passed += 1;
}

// 1. Default constructor + version matrix (2019 / 2022 / 2025) + invalid version
test("version_matrix_and_gating", () => {
  const def = new TsqlLiteWasmDb();
  assert.equal(def.sql_version(), "2022");
  assert.throws(() => TsqlLiteWasmDb.with_version("2017"));
  assert.throws(() => TsqlLiteWasmDb.with_version("not-a-version"));

  const db19 = TsqlLiteWasmDb.with_version("2019");
  assert.equal(db19.sql_version(), "2019");
  const r19 = JSON.parse(
    db19.query(
      "SELECT SERVERPROPERTY('PRODUCTMAJORVERSION'), SERVERPROPERTY('RESOURCEVERSION'), @@MICROSOFTVERSION, DATABASEPROPERTYEX('master', 'Version');"
    )
  );
  assert.deepEqual(r19.rows[0], ["15", "15.00.2000", 0x0f0007d0, 904]);
  assert.throws(() => db19.query("SELECT DATETRUNC(day, GETDATE());"));
  assert.throws(() =>
    db19.query("SELECT JSON_OBJECTAGG(k:v) FROM (VALUES ('a', 1)) t(k, v);")
  );
  assert.throws(() => db19.exec("CREATE TABLE dbo.V (Vec VECTOR(3));"));

  const db22 = TsqlLiteWasmDb.with_version("2022");
  assert.equal(db22.sql_version(), "2022");
  const dt22 = JSON.parse(db22.query("SELECT DATETRUNC(year, CAST('2024-06-15' AS DATE));"));
  assert.equal(dt22.rows.length, 1);
  assert.throws(() =>
    db22.query("SELECT JSON_OBJECTAGG(k:v) FROM (VALUES ('a', 1)) t(k, v);")
  );

  const db25 = TsqlLiteWasmDb.with_version("2025");
  assert.equal(db25.sql_version(), "2025");
  const r25 = JSON.parse(
    db25.query(
      "SELECT SERVERPROPERTY('PRODUCTMAJORVERSION'), SERVERPROPERTY('EDITION'), DATABASEPROPERTYEX('master', 'Version');"
    )
  );
  assert.deepEqual(r25.rows[0], ["17", "Enterprise Developer Edition (64-bit)", 998]);
  const jagg = JSON.parse(
    db25.query("SELECT JSON_OBJECTAGG(k:v) FROM (VALUES ('a', 1), ('b', 2)) t(k, v);")
  );
  assert.equal(jagg.rows.length, 1);
});

// 2. Unicode, special chars, quotes & XML/JSON escaping across JS<->WASM UTF-8 boundary
test("unicode_and_escaping_roundtrip", () => {
  const db = new TsqlLiteWasmDb();
  db.exec("CREATE TABLE dbo.Texts (Id INT PRIMARY KEY, Val NVARCHAR(200) NULL);");
  const samples = [
    [1, "Café O'Reilly"],
    [2, "東京 ラーメン"],
    [3, "rockets 🚀 & <tags> \"quotes\""],
    [4, null],
  ];
  for (const [id, val] of samples) {
    if (val === null) {
      db.exec(`INSERT INTO dbo.Texts VALUES (${id}, NULL);`);
    } else {
      const esc = val.replaceAll("'", "''");
      db.exec(`INSERT INTO dbo.Texts VALUES (${id}, N'${esc}');`);
    }
  }
  const got = JSON.parse(db.query("SELECT Id, Val FROM dbo.Texts ORDER BY Id;"));
  assert.deepEqual(got.rows, samples);
});

// 3. Large payload (1,000 rows via CTE), aggregates, window functions, OFFSET/FETCH
test("bulk_1000_rows_agg_window_paging", () => {
  const db = new TsqlLiteWasmDb();
  db.exec_batch(`
    CREATE TABLE dbo.Metrics (Id INT PRIMARY KEY, Grp INT NOT NULL, Amt DECIMAL(18, 4) NOT NULL);
    WITH N(n) AS (
      SELECT 1
      UNION ALL
      SELECT n + 1 FROM N WHERE n < 1000
    )
    INSERT INTO dbo.Metrics (Id, Grp, Amt)
    SELECT n, n % 5, CAST(n AS DECIMAL(18, 4)) * 0.25
    FROM N
    OPTION (MAXRECURSION 0);
  `);
  const agg = JSON.parse(
    db.query("SELECT COUNT(*), MIN(Id), MAX(Id) FROM dbo.Metrics;")
  );
  assert.deepEqual(agg.rows, [[1000, 1, 1000]]);

  const grp = JSON.parse(
    db.query("SELECT Grp, COUNT(*) AS C FROM dbo.Metrics GROUP BY Grp HAVING COUNT(*) = 200 ORDER BY Grp;")
  );
  assert.equal(grp.rows.length, 5);

  const paged = JSON.parse(
    db.query(`
      SELECT Id, ROW_NUMBER() OVER (ORDER BY Id) AS rn, LAG(Id) OVER (ORDER BY Id) AS prev_id
      FROM dbo.Metrics
      ORDER BY Id
      OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY;
    `)
  );
  assert.deepEqual(
    paged.rows,
    [
      [11, 11, 10],
      [12, 12, 11],
      [13, 13, 12],
      [14, 14, 13],
      [15, 15, 14],
    ]
  );
});

// 4. Error handling & recovery (DB stays healthy after every thrown exception)
test("errors_and_post_error_recovery", () => {
  const db = new TsqlLiteWasmDb();
  db.exec("CREATE TABLE dbo.Strict (Id INT PRIMARY KEY, Amt INT NOT NULL, CONSTRAINT CK_Pos CHECK (Amt >= 0));");
  db.exec("INSERT INTO dbo.Strict VALUES (1, 10);");

  assert.throws(() => db.exec("SELECT 1;"), /use query\(\)/);
  assert.throws(() => db.query("SELECT * FROM dbo.DoesNotExist;"));
  assert.throws(() => db.query("SELECT FROM WHERE;"));
  assert.throws(() => db.exec("INSERT INTO dbo.Strict VALUES (1, 20);")); // PK 2627
  assert.throws(() => db.exec("INSERT INTO dbo.Strict VALUES (2, NULL);")); // NOT NULL 515
  assert.throws(() => db.exec("INSERT INTO dbo.Strict VALUES (3, -5);")); // CHECK 547
  assert.throws(() => db.query("SELECT 1 / 0;")); // DIV/0 8134

  // State remains uncorrupted after all errors.
  const ok = JSON.parse(db.query("SELECT Id, Amt FROM dbo.Strict;"));
  assert.deepEqual(ok.rows, [[1, 10]]);
});

// 5. Transactions, savepoints & TRY/CATCH
test("transactions_savepoints_and_try_catch", () => {
  const db = new TsqlLiteWasmDb();
  db.exec_batch(`
    CREATE TABLE dbo.Ledger (Id INT PRIMARY KEY, Note NVARCHAR(30));
    BEGIN TRANSACTION;
      INSERT INTO dbo.Ledger VALUES (1, N'keep');
      SAVE TRANSACTION sp1;
      INSERT INTO dbo.Ledger VALUES (2, N'revert');
      ROLLBACK TRANSACTION sp1;
    COMMIT TRANSACTION;
  `);
  const rows = JSON.parse(db.query("SELECT Id, Note FROM dbo.Ledger ORDER BY Id;"));
  assert.deepEqual(rows.rows, [[1, "keep"]]);

  const tc = JSON.parse(
    db.query_batch(`
      DECLARE @err INT = 0;
      BEGIN TRY
        SELECT 1 / 0 AS x;
      END TRY
      BEGIN CATCH
        SET @err = ERROR_NUMBER();
      END CATCH;
      SELECT @err AS err_num;
    `)
  );
  assert.equal(tc.at(-1).rows[0][0], 8134);
});

// 6. Cross-session isolation (#temp tables, @vars, @@TRANCOUNT, close_session)
test("multi_session_isolation_and_close", () => {
  const db = new TsqlLiteWasmDb();
  const s1 = db.create_session();
  const s2 = db.create_session();

  db.exec_session(s1, "CREATE TABLE #t (v INT);");
  db.exec_session(s1, "INSERT INTO #t VALUES (111);");
  db.exec_session(s2, "CREATE TABLE #t (v INT);");
  db.exec_session(s2, "INSERT INTO #t VALUES (222);");

  db.exec_session(s1, "BEGIN TRANSACTION;");
  assert.deepEqual(JSON.parse(db.query_session(s1, "SELECT @@TRANCOUNT;")).rows, [[1]]);
  assert.deepEqual(JSON.parse(db.query_session(s2, "SELECT @@TRANCOUNT;")).rows, [[0]]);
  assert.deepEqual(JSON.parse(db.query_session(s1, "SELECT v FROM #t;")).rows, [[111]]);
  assert.deepEqual(JSON.parse(db.query_session(s2, "SELECT v FROM #t;")).rows, [[222]]);

  const opts = JSON.parse(db.session_options(s1));
  assert.ok(opts);
  const tr = JSON.parse(db.trace_exec_batch("SELECT 42 AS answer;"));
  assert.ok(tr);

  db.exec_session(s1, "ROLLBACK TRANSACTION;");
  db.close_session(s1);
  assert.throws(() => db.query_session(s1, "SELECT 1;"));
  // s2 stays healthy after s1 closes.
  assert.deepEqual(JSON.parse(db.query_session(s2, "SELECT v FROM #t;")).rows, [[222]]);
  db.close_session(s2);
});

// 7. JSON, XML & exact DECIMAL / VARBINARY / UNIQUEIDENTIFIER
test("json_xml_decimal_binary_and_guid", () => {
  const db = new TsqlLiteWasmDb();
  const dec = JSON.parse(
    db.query("SELECT CAST(0.1 AS DECIMAL(18, 4)) + CAST(0.2 AS DECIMAL(18, 4)) AS s;")
  );
  assert.equal(String(dec.rows[0][0]), "0.3000");

  const jm = JSON.parse(
    db.query(`SELECT JSON_VALUE(JSON_MODIFY(N'{"a":1}', '$.a', 42), '$.a') AS v;`)
  );
  assert.equal(String(jm.rows[0][0]), "42");

  const oj = JSON.parse(
    db.query("SELECT [key], [value] FROM OPENJSON(N'{\"k1\":\"v1\",\"k2\":\"v2\"}') ORDER BY [key];")
  );
  assert.deepEqual(oj.rows, [
    ["k1", "v1"],
    ["k2", "v2"],
  ]);

  const fx = JSON.parse(
    db.query("SELECT Id, Name FROM (VALUES (1, N'a&b<c')) t(Id, Name) FOR XML PATH('r');")
  );
  assert.ok(String(fx.rows[0][0]).includes("a&amp;b&lt;c"));

  const bin = JSON.parse(db.query("SELECT 0xDEADBEEF AS b;"));
  assert.equal(String(bin.rows[0][0]).toUpperCase(), "0XDEADBEEF");
});

// 8. CDC full lifecycle + query_batch + checkpoint export/restore (incl. corrupt JSON guard)
test("cdc_and_checkpoint_roundtrip", () => {
  const db = new TsqlLiteWasmDb();
  db.exec("EXEC sys.sp_cdc_enable_db;");
  db.exec("CREATE TABLE dbo.Orders (Id INT PRIMARY KEY, Name NVARCHAR(50) NULL, Qty INT NOT NULL);");
  db.exec(
    "EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL, @supports_net_changes = 1;"
  );
  db.exec_batch(`
    INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (1, N'Alpha', 10);
    INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (2, N'Beta', 5);
    UPDATE dbo.Orders SET Qty = 25 WHERE Id = 1;
    DELETE FROM dbo.Orders WHERE Id = 2;
  `);

  // Rolled-back insert leaves zero CDC rows.
  db.exec_batch(`
    BEGIN TRANSACTION;
      INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (99, N'Ghost', 1);
    ROLLBACK TRANSACTION;
  `);

  const batchSets = JSON.parse(
    db.query_batch(`
      DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
      DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
      SELECT __$operation, Id, Qty, __$update_mask FROM cdc.dbo_Orders_CT ORDER BY __$start_lsn, __$seqval;
      SELECT * FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all');
      SELECT * FROM cdc.fn_cdc_get_net_changes_dbo_Orders(@from, @to, N'all');
    `)
  );
  assert.equal(batchSets.length, 3);
  assert.equal(batchSets[0].rows.length, 5);
  assert.equal(batchSets[0].rows[0][3], "0x07");
  assert.equal(batchSets[0].rows[3][3], "0x04");
  assert.equal(batchSets[1].rows.length, 4);
  assert.deepEqual(batchSets[2].columns, [
    "__$start_lsn",
    "__$operation",
    "__$update_mask",
    "Id",
    "Name",
    "Qty",
  ]);
  assert.equal(batchSets[2].rows.length, 1);
  assert.equal(batchSets[2].rows[0][5], 25);

  const plan = JSON.parse(db.explain_sql("SELECT Id FROM dbo.Orders WHERE Id = 1;"));
  assert.ok(plan);

  const snap = db.export_checkpoint();
  const restored = new TsqlLiteWasmDb();
  assert.throws(() => restored.import_checkpoint("{not valid json"));
  restored.import_checkpoint(snap);
  assert.deepEqual(
    JSON.parse(restored.query("SELECT Id, Name, Qty FROM dbo.Orders ORDER BY Id;")).rows,
    [[1, "Alpha", 25]]
  );
  assert.equal(
    JSON.parse(restored.query("SELECT COUNT(*) FROM cdc.dbo_Orders_CT;")).rows[0][0],
    5
  );
});

// 9. Repeated reset() stability (25 cycles, sessions remain usable & state wiped)
test("repeated_reset_cycles", () => {
  const db = new TsqlLiteWasmDb();
  const sid = db.create_session();
  for (let i = 0; i < 25; i++) {
    db.exec_session(sid, `CREATE TABLE dbo.R${i} (Id INT PRIMARY KEY);`);
    db.exec_session(sid, `INSERT INTO dbo.R${i} VALUES (${i});`);
    assert.deepEqual(JSON.parse(db.query_session(sid, `SELECT Id FROM dbo.R${i};`)).rows, [[i]]);
    db.reset();
    assert.deepEqual(JSON.parse(db.query_session(sid, "SELECT @@TRANCOUNT;")).rows, [[0]]);
    assert.throws(() => db.query_session(sid, `SELECT * FROM dbo.R${i};`));
    assert.deepEqual(JSON.parse(db.query("SELECT 1;")).rows, [[1]]);
  }
  db.close_session(sid);
});

// 10. wasm32-sensitive host APIs (clock, RNG, UUID, crypto, WAITFOR, SERVERPROPERTY('ProcessID'))
test("wasm32_host_apis_no_panic", () => {
  const db = new TsqlLiteWasmDb();
  const r = JSON.parse(
    db.query(
      "SELECT SERVERPROPERTY('ProcessID'), GETDATE(), RAND(), NEWID(), CRYPT_GEN_RANDOM(16), HASHBYTES('SHA2_256', 'hello');"
    )
  );
  assert.equal(r.rows[0][0], 1);
  assert.ok(r.rows[0][1] !== null);
  assert.ok(Number.isFinite(Number(r.rows[0][2])));
  assert.ok(String(r.rows[0][3]).length >= 32);
  assert.ok(String(r.rows[0][4]).toUpperCase().startsWith("0X"));
  assert.ok(String(r.rows[0][5]).toUpperCase().startsWith("0X"));

  // WAITFOR must be a safe non-blocking no-op on wasm32.
  db.exec("WAITFOR DELAY '00:00:00.001';");
  // Unusable filesystem commands must return clean errors, never panic.
  assert.throws(() => db.exec("BULK INSERT dbo.NoSuchTable FROM '/tmp/nope.csv';"));
});

console.log(`WASM smoke suite passed ${passed}/${passed} groups in ${(performance.now() - t0).toFixed(1)} ms`);
