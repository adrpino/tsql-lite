import { Connection, Request, TYPES } from "tedious";

const HOST = process.env.TDS_HOST || "127.0.0.1";
const PORT = Number(process.env.TDS_PORT || "1433");
const USER = process.env.TDS_USER || "sa";
const PASS = process.env.TDS_PASS || "";
const MODE = process.env.TDS_MODE || "tls"; // "tls" | "plain"

let passed = 0;
const failures = [];

function assert(cond, msg) {
  if (!cond) throw new Error(msg);
}

async function check(name, fn) {
  try {
    await fn();
    passed++;
    console.log(`  PASS [${name}]`);
  } catch (err) {
    const msg = `${err?.name || "Error"}(code=${err?.code ?? ""}, number=${err?.number ?? ""}): ${err?.message || err}`;
    failures.push(`FAIL [${name}]: ${msg}`);
    console.log(`  FAIL [${name}]: ${msg}`);
  }
}

function makeConfig(password = PASS, mode = MODE) {
  return {
    server: HOST,
    authentication: {
      type: "default",
      options: { userName: USER, password },
    },
    options: {
      port: PORT,
      database: "master",
      encrypt: mode === "tls",
      trustServerCertificate: true,
      connectTimeout: 5000,
      requestTimeout: 10000,
    },
  };
}

function connect(password = PASS, mode = MODE) {
  return new Promise((resolve, reject) => {
    const conn = new Connection(makeConfig(password, mode));
    conn.on("connect", (err) => {
      if (err) reject(err);
      else resolve(conn);
    });
    conn.on("error", () => {});
    conn.connect();
  });
}

function execSql(conn, sql, params = []) {
  return new Promise((resolve, reject) => {
    const rows = [];
    const req = new Request(sql, (err, rowCount) => {
      if (err) reject(err);
      else resolve({ rowCount, rows });
    });
    for (const p of params) {
      req.addParameter(p.name, p.type, p.value, p.options);
    }
    req.on("row", (columns) => {
      rows.push(columns.map((c) => c.value));
    });
    conn.execSql(req);
  });
}

function execSqlBatch(conn, sql) {
  return new Promise((resolve, reject) => {
    const rows = [];
    const req = new Request(sql, (err, rowCount) => {
      if (err) reject(err);
      else resolve({ rowCount, rows });
    });
    req.on("row", (columns) => {
      rows.push(columns.map((c) => c.value));
    });
    conn.execSqlBatch(req);
  });
}

function callProc(conn, name, params = [], outputParams = []) {
  return new Promise((resolve, reject) => {
    const rows = [];
    const outputs = {};
    const req = new Request(name, (err, rowCount) => {
      if (err) reject(err);
      else resolve({ rowCount, rows, outputs });
    });
    for (const p of params) {
      req.addParameter(p.name, p.type, p.value, p.options);
    }
    for (const p of outputParams) {
      req.addOutputParameter(p.name, p.type, p.value, p.options);
    }
    req.on("row", (columns) => {
      rows.push(columns.map((c) => c.value));
    });
    req.on("returnValue", (paramName, value) => {
      outputs[paramName] = value;
    });
    conn.callProcedure(req);
  });
}

function beginTx(conn) {
  return new Promise((resolve, reject) =>
    conn.beginTransaction((err) => (err ? reject(err) : resolve()))
  );
}

function rollbackTx(conn) {
  return new Promise((resolve, reject) =>
    conn.rollbackTransaction((err) => (err ? reject(err) : resolve()))
  );
}

function commitTx(conn) {
  return new Promise((resolve, reject) =>
    conn.commitTransaction((err) => (err ? reject(err) : resolve()))
  );
}

console.log(`=== Node tedious compatibility suite (mode=${MODE}) ===`);

await check(`${MODE}_bad_password`, async () => {
  let gotErr = null;
  try {
    const c = await connect(PASS + "_WRONG");
    c.close();
  } catch (e) {
    gotErr = e;
  }
  assert(gotErr !== null, "expected login failure with wrong password");
  const msg = String(gotErr.message || "").toLowerCase();
  assert(
    gotErr.number === 18456 || gotErr.code === "ELOGIN" || msg.includes("login failed"),
    `unexpected error: number=${gotErr.number} code=${gotErr.code} msg=${gotErr.message}`
  );
});

let conn;
try {
  conn = await connect();
  console.log("  Connected to TDS server");

  await check(`${MODE}_seed_objects`, async () => {
    await execSqlBatch(
      conn,
      `IF OBJECT_ID('dbo.vTdOrders', 'V') IS NOT NULL DROP VIEW dbo.vTdOrders;
       IF OBJECT_ID('dbo.TdOrders', 'U') IS NOT NULL DROP TABLE dbo.TdOrders;
       IF OBJECT_ID('dbo.TdCustomers', 'U') IS NOT NULL DROP TABLE dbo.TdCustomers;
       IF OBJECT_ID('dbo.usp_TdEcho', 'P') IS NOT NULL DROP PROCEDURE dbo.usp_TdEcho;
       CREATE TABLE dbo.TdCustomers (Id INT NOT NULL PRIMARY KEY, Name NVARCHAR(50) NOT NULL);
       CREATE TABLE dbo.TdOrders (
         OrderId INT NOT NULL PRIMARY KEY,
         CustomerId INT NOT NULL CONSTRAINT FK_TdOrders_Cust FOREIGN KEY REFERENCES dbo.TdCustomers(Id),
         Amount DECIMAL(10,2) NOT NULL,
         IsPaid BIT NOT NULL,
         RefId UNIQUEIDENTIFIER NULL,
         Payload VARBINARY(MAX) NULL,
         Notes NVARCHAR(MAX) NULL
       );
       CREATE VIEW dbo.vTdOrders AS
         SELECT o.OrderId, c.Name AS CustomerName, o.Amount
         FROM dbo.TdOrders o LEFT JOIN dbo.TdCustomers c ON c.Id = o.CustomerId;
       INSERT INTO dbo.TdCustomers (Id, Name) VALUES (1, N'Ada');`
    );
    await execSqlBatch(
      conn,
      "CREATE PROCEDURE dbo.usp_TdEcho @Msg NVARCHAR(50), @OutVal INT OUTPUT AS BEGIN SET @OutVal = 42; SELECT @Msg AS Echo; END"
    );
  });

  await check(`${MODE}_typed_params_and_40kb_lob`, async () => {
    const bigBin = Buffer.alloc(40_000, 0x42);
    const bigTxt = "Z".repeat(40_000);
    const guid = "550e8400-e29b-41d4-a716-446655440000";
    await execSql(
      conn,
      `INSERT INTO dbo.TdOrders (OrderId, CustomerId, Amount, IsPaid, RefId, Payload, Notes)
       VALUES (@id, @cid, @amt, @paid, @ref, @bin, @txt)`,
      [
        { name: "id", type: TYPES.Int, value: 10 },
        { name: "cid", type: TYPES.Int, value: 1 },
        { name: "amt", type: TYPES.Decimal, value: 123.45, options: { precision: 10, scale: 2 } },
        { name: "paid", type: TYPES.Bit, value: true },
        { name: "ref", type: TYPES.UniqueIdentifier, value: guid },
        { name: "bin", type: TYPES.VarBinary, value: bigBin, options: { length: Infinity } },
        { name: "txt", type: TYPES.NVarChar, value: bigTxt, options: { length: Infinity } },
      ]
    );
    const { rows } = await execSql(
      conn,
      "SELECT OrderId, Amount, IsPaid, RefId, DATALENGTH(Payload), LEN(Notes) FROM dbo.TdOrders WHERE OrderId = @id",
      [{ name: "id", type: TYPES.Int, value: 10 }]
    );
    assert(rows.length === 1, `expected 1 row, got ${rows.length}`);
    assert(rows[0][0] === 10, `OrderId=${rows[0][0]}`);
    assert(Number(rows[0][1]) === 123.45, `Amount=${rows[0][1]}`);
    assert(rows[0][2] === true, `IsPaid=${rows[0][2]}`);
    assert(String(rows[0][3]).toLowerCase() === guid, `RefId=${rows[0][3]}`);
    assert(rows[0][4] === 40_000, `Payload len=${rows[0][4]}`);
    assert(rows[0][5] === 40_000, `Notes len=${rows[0][5]}`);
  });

  await check(`${MODE}_tx_rollback_and_pk_2627_commit`, async () => {
    await beginTx(conn);
    await execSqlBatch(conn, "INSERT INTO dbo.TdCustomers (Id, Name) VALUES (99, N'Temp')");
    await rollbackTx(conn);
    const after = await execSqlBatch(conn, "SELECT COUNT(*) FROM dbo.TdCustomers WHERE Id = 99");
    assert(after.rows[0][0] === 0, `rollback failed: count=${after.rows[0][0]}`);

    await beginTx(conn);
    let pkErr = null;
    try {
      await execSqlBatch(conn, "INSERT INTO dbo.TdCustomers (Id, Name) VALUES (1, N'Dup')");
    } catch (e) {
      pkErr = e;
    }
    assert(pkErr && pkErr.number === 2627, `expected 2627, got ${pkErr?.number}: ${pkErr?.message}`);
    await commitTx(conn);
  });

  await check(`${MODE}_proc_rpc_output_param`, async () => {
    const { rows, outputs } = await callProc(
      conn,
      "dbo.usp_TdEcho",
      [{ name: "Msg", type: TYPES.NVarChar, value: "hello" }],
      [{ name: "OutVal", type: TYPES.Int }]
    );
    assert(rows.length === 1 && rows[0][0] === "hello", `rows=${JSON.stringify(rows)}`);
    assert(outputs.OutVal === 42, `outputs=${JSON.stringify(outputs)}`);
  });

  await check(`${MODE}_non_ascii_use_db`, async () => {
    await execSqlBatch(conn, "IF DB_ID(N'café_node') IS NULL CREATE DATABASE [café_node]");
    await execSqlBatch(conn, "USE [café_node]");
    const { rows } = await execSqlBatch(conn, "SELECT DB_NAME()");
    assert(rows[0][0] === "café_node", `DB_NAME=${rows[0][0]}`);
    await execSqlBatch(conn, "USE [master]");
  });

  await check(`${MODE}_catalog_sp_tables_columns_fkeys`, async () => {
    const t = await callProc(conn, "sp_tables", [
      { name: "table_name", type: TYPES.NVarChar, value: "%TdOrders%" },
    ]);
    assert(t.rows.length >= 2, `sp_tables rows=${t.rows.length}`);

    const c = await callProc(conn, "sp_columns_100", [
      { name: "table_name", type: TYPES.NVarChar, value: "vTdOrders" },
      { name: "table_owner", type: TYPES.NVarChar, value: "dbo" },
    ]);
    assert(c.rows.length === 3, `sp_columns_100(vTdOrders) rows=${c.rows.length}`);

    const fk = await callProc(conn, "sp_fkeys", [
      { name: "pktable_name", type: TYPES.NVarChar, value: "TdCustomers" },
      { name: "pktable_owner", type: TYPES.NVarChar, value: "dbo" },
    ]);
    assert(fk.rows.length === 1, `sp_fkeys rows=${fk.rows.length}`);
  });
} catch (err) {
  failures.push(`FAIL [${MODE}_connect]: ${err?.name || "Error"}: ${err?.message || err}`);
  console.log(`  FAIL [${MODE}_connect]: ${err?.name || "Error"}: ${err?.message || err}`);
} finally {
  if (conn) conn.close();
}

console.log(`SUMMARY (tedious/${MODE}): ${passed} passed, ${failures.length} failed`);
if (failures.length > 0) process.exit(1);
