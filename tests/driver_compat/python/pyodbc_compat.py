import os
import sys
from decimal import Decimal
import pyodbc
import sqlalchemy as sa
from urllib.parse import quote_plus

HOST = os.environ.get("TDS_HOST", "127.0.0.1")
PORT = os.environ.get("TDS_PORT", "1433")
USER = os.environ.get("TDS_USER", "sa")
PASS = os.environ.get("TDS_PASS", "")
MODE = os.environ.get("TDS_MODE", "tls")  # "tls" | "strict" | "plain"
CERT = os.environ.get("TDS_CERT", "/lib/server.crt")

passed = 0
failures = []


def check(name, fn):
    global passed
    try:
        fn()
        passed += 1
        print(f"  PASS [{name}]")
    except Exception as e:
        msg = f"FAIL [{name}]: {type(e).__name__}: {e}"
        failures.append(msg)
        print("  " + msg)


def conn_str(password=PASS, mode=MODE):
    base = (
        f"DRIVER={{ODBC Driver 18 for SQL Server}};"
        f"SERVER={HOST},{PORT};DATABASE=master;UID={USER};PWD={password};LoginTimeout=5;"
    )
    if mode == "tls":
        return base + "Encrypt=yes;TrustServerCertificate=yes;"
    if mode == "strict":
        return base + f"Encrypt=strict;ServerCertificate={CERT};HostNameInCertificate=localhost;"
    return base + "Encrypt=no;"


print(f"=== Python pyodbc + SQLAlchemy compatibility suite (mode={MODE}) ===")


def test_bad_password():
    try:
        c = pyodbc.connect(conn_str(password=PASS + "_WRONG"))
        c.close()
        raise AssertionError("expected login failure with wrong password")
    except pyodbc.Error as e:
        s = str(e).lower()
        assert "28000" in s or "18456" in s or "login failed" in s, f"unexpected error: {e}"


check(f"{MODE}_bad_password", test_bad_password)

conn = None
try:
    conn = pyodbc.connect(conn_str(), autocommit=True)
    cur = conn.cursor()
    print("  Connected to TDS server")

    def seed():
        cur.execute("IF OBJECT_ID('dbo.vPyOrders', 'V') IS NOT NULL DROP VIEW dbo.vPyOrders")
        cur.execute("IF OBJECT_ID('dbo.PyOrders', 'U') IS NOT NULL DROP TABLE dbo.PyOrders")
        cur.execute("IF OBJECT_ID('dbo.PyCustomers', 'U') IS NOT NULL DROP TABLE dbo.PyCustomers")
        cur.execute("CREATE TABLE dbo.PyCustomers (Id INT NOT NULL PRIMARY KEY, Name NVARCHAR(50) NOT NULL)")
        cur.execute(
            """CREATE TABLE dbo.PyOrders (
                 OrderId INT NOT NULL PRIMARY KEY,
                 CustomerId INT NOT NULL CONSTRAINT FK_PyOrders_Cust FOREIGN KEY REFERENCES dbo.PyCustomers(Id),
                 Amount DECIMAL(10,2) NOT NULL,
                 IsPaid BIT NOT NULL,
                 Payload VARBINARY(MAX) NULL,
                 Notes NVARCHAR(MAX) NULL
               )"""
        )
        cur.execute("CREATE INDEX IX_PyOrders_Cust ON dbo.PyOrders(CustomerId)")
        cur.execute(
            """CREATE VIEW dbo.vPyOrders AS
               SELECT o.OrderId, c.Name AS CustomerName, o.Amount
               FROM dbo.PyOrders o LEFT JOIN dbo.PyCustomers c ON c.Id = o.CustomerId"""
        )
        cur.execute("INSERT INTO dbo.PyCustomers (Id, Name) VALUES (1, N'Ada')")

    check(f"{MODE}_seed_objects", seed)

    def typed_params_and_lob():
        big_bin = bytes([i & 0x7F for i in range(40_000)])
        big_txt = "P" * 40_000
        cur.execute(
            """INSERT INTO dbo.PyOrders (OrderId, CustomerId, Amount, IsPaid, Payload, Notes)
               VALUES (?, ?, ?, ?, ?, ?)""",
            10,
            1,
            Decimal("123.45"),
            True,
            big_bin,
            big_txt,
        )
        row = cur.execute(
            "SELECT OrderId, Amount, IsPaid, DATALENGTH(Payload), LEN(Notes) FROM dbo.PyOrders WHERE OrderId = ?",
            10,
        ).fetchone()
        while cur.nextset():
            pass
        assert row is not None
        assert row[0] == 10 and Decimal(str(row[1])) == Decimal("123.45") and bool(row[2]) is True
        assert row[3] == 40_000 and row[4] == 40_000, f"LOB len mismatch: {row[3]}, {row[4]}"

    check(f"{MODE}_typed_params_and_40kb_lob", typed_params_and_lob)

    def tx_rollback_and_pk():
        conn.autocommit = False
        try:
            cur.execute("INSERT INTO dbo.PyCustomers (Id, Name) VALUES (99, N'Temp')")
            conn.rollback()
            cnt = cur.execute("SELECT COUNT(*) FROM dbo.PyCustomers WHERE Id = 99").fetchone()[0]
            while cur.nextset():
                pass
            assert cnt == 0, f"rollback failed: {cnt}"

            try:
                cur.execute("INSERT INTO dbo.PyCustomers (Id, Name) VALUES (1, N'Dup')")
                raise AssertionError("expected PK 2627")
            except pyodbc.Error as e:
                assert "2627" in str(e) or "duplicate" in str(e).lower(), f"unexpected PK error: {e}"
            conn.commit()
        finally:
            conn.autocommit = True

    check(f"{MODE}_tx_rollback_and_pk_2627_commit", tx_rollback_and_pk)

    def non_ascii_use():
        cur.execute("IF DB_ID(N'café_py') IS NULL CREATE DATABASE [café_py]")
        cur.execute("USE [café_py]")
        db_name = cur.execute("SELECT DB_NAME()").fetchone()[0]
        while cur.nextset():
            pass
        assert db_name == "café_py", f"DB_NAME={db_name!r}"
        cur.execute("USE [master]")

    check(f"{MODE}_non_ascii_use_db", non_ascii_use)

    def odbc_catalog():
        tables = [r.table_name for r in cur.tables(schema="dbo", table="%PyOrders%")]
        assert "PyOrders" in tables and "vPyOrders" in tables, f"tables={tables}"

        vcols = list(cur.columns(schema="dbo", table="vPyOrders"))
        assert len(vcols) == 3, f"view cols={len(vcols)}"

        pks = [r.column_name for r in cur.primaryKeys(schema="dbo", table="PyOrders")]
        assert pks == ["OrderId"], f"pks={pks}"

        fks = list(cur.foreignKeys(table="PyCustomers", schema="dbo"))
        assert len(fks) == 1, f"fks={fks}"

        stats = list(cur.statistics(table="PyOrders", schema="dbo"))
        assert any((r.index_name or "") == "IX_PyOrders_Cust" for r in stats), f"stats={stats}"

        types = list(cur.getTypeInfo())
        assert len(types) >= 20, f"getTypeInfo len={len(types)}"

    check(f"{MODE}_odbc_catalog_methods", odbc_catalog)

    def sqlalchemy_inspect():
        url = f"mssql+pyodbc:///?odbc_connect={quote_plus(conn_str())}"
        engine = sa.create_engine(url)
        try:
            insp = sa.inspect(engine)
            t_names = insp.get_table_names(schema="dbo")
            assert "PyOrders" in t_names, f"SA tables={t_names}"
            v_names = insp.get_view_names(schema="dbo")
            assert "vPyOrders" in v_names, f"SA views={v_names}"
            cols = [c["name"] for c in insp.get_columns("PyOrders", schema="dbo")]
            assert "OrderId" in cols and "Amount" in cols, f"SA cols={cols}"
        finally:
            engine.dispose()

    check(f"{MODE}_sqlalchemy_inspect", sqlalchemy_inspect)

except Exception as e:
    msg = f"FAIL [{MODE}_connect]: {type(e).__name__}: {e}"
    failures.append(msg)
    print("  " + msg)
finally:
    if conn is not None:
        conn.close()

print(f"SUMMARY (pyodbc/{MODE}): {passed} passed, {len(failures)} failed")
if failures:
    sys.exit(1)
