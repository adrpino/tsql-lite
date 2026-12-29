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

// 1. Default constructor + version selection + invalid version error
const db = new TsqlLiteWasmDb();
assert.equal(db.sql_version(), "2022");
assert.throws(() => TsqlLiteWasmDb.with_version("2017"));

const db19 = TsqlLiteWasmDb.with_version("2019");
assert.equal(db19.sql_version(), "2019");
assert.throws(() => db19.query("SELECT DATETRUNC(day, GETDATE());"));

const db25 = TsqlLiteWasmDb.with_version("2025");
assert.equal(db25.sql_version(), "2025");
const v25 = JSON.parse(db25.query("SELECT SERVERPROPERTY('PRODUCTMAJORVERSION') AS maj;"));
assert.equal(v25.rows[0][0], "17");

// 2. exec() accepts non-query EXEC (CDC enable) and rejects SELECT
assert.throws(() => db.exec("SELECT 1;"), /use query\(\)/);
db.exec("EXEC sys.sp_cdc_enable_db;");
db.exec("CREATE TABLE dbo.Orders (Id INT PRIMARY KEY, Name NVARCHAR(50) NULL, Qty INT NOT NULL);");
db.exec(
  "EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL, @supports_net_changes = 1;"
);

// 3. exec_batch() DDL/DML + CDC capture verification
db.exec_batch(`
  INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (1, N'Alpha', 10);
  INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (2, N'Beta', 5);
  UPDATE dbo.Orders SET Qty = 25 WHERE Id = 1;
  DELETE FROM dbo.Orders WHERE Id = 2;
`);

const orders = JSON.parse(db.query("SELECT Id, Name, Qty FROM dbo.Orders ORDER BY Id;"));
assert.deepEqual(orders.rows, [[1, "Alpha", 25]]);

const ct = JSON.parse(
  db.query("SELECT __$operation, Id, Name, Qty, __$update_mask FROM cdc.dbo_Orders_CT ORDER BY __$start_lsn, __$seqval;")
);
assert.equal(ct.rows.length, 5);
assert.equal(ct.rows[0][4], "0x07");
assert.equal(ct.rows[3][4], "0x04");
assert.equal(ct.rows[4][4], "0x07");

// 4. query_batch() multi-statement & CDC TVFs
const batchSets = JSON.parse(
  db.query_batch(`
    DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
    DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
    SELECT * FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all');
    SELECT * FROM cdc.fn_cdc_get_net_changes_dbo_Orders(@from, @to, N'all');
  `)
);
assert.equal(batchSets.length, 2);
assert.equal(batchSets[0].rows.length, 4);
assert.deepEqual(batchSets[1].columns, [
  "__$start_lsn",
  "__$operation",
  "__$update_mask",
  "Id",
  "Name",
  "Qty",
]);
assert.equal(batchSets[1].rows.length, 1);
assert.equal(batchSets[1].rows[0][5], 25);

// 5. explain_sql() + checkpoint export/import roundtrip
const plan = JSON.parse(db.explain_sql("SELECT Id FROM dbo.Orders WHERE Id = 1;"));
assert.ok(plan);

const snap = db.export_checkpoint();
const restored = new TsqlLiteWasmDb();
restored.import_checkpoint(snap);
const restoredRows = JSON.parse(restored.query("SELECT Id, Name, Qty FROM dbo.Orders ORDER BY Id;"));
assert.deepEqual(restoredRows.rows, orders.rows);

// 6. Isolated sessions + reset() clears state in place without invalidating sessions
const sid = restored.create_session();
restored.exec_session(sid, "BEGIN TRANSACTION;");
const tc = JSON.parse(restored.query_session(sid, "SELECT @@TRANCOUNT AS tc;"));
assert.deepEqual(tc.rows, [[1]]);

restored.reset();
const tcAfter = JSON.parse(restored.query_session(sid, "SELECT @@TRANCOUNT AS tc;"));
assert.deepEqual(tcAfter.rows, [[0]]);
assert.throws(() => restored.query_session(sid, "SELECT * FROM dbo.Orders;"));
const alive = JSON.parse(restored.query("SELECT 1 AS ok;"));
assert.deepEqual(alive.rows, [[1]]);
assert.throws(() => restored.query("SELECT * FROM dbo.Orders;"));

// 7. Error handling on invalid SQL / missing object
assert.throws(() => db.query("SELECT * FROM dbo.DoesNotExist;"));
assert.throws(() => db.query("SELECT FROM WHERE;"));

console.log(`WASM smoke suite passed all checks in ${(performance.now() - t0).toFixed(1)} ms`);
