import concurrent.futures
import os
import shutil
import subprocess
import sys
import tempfile
from decimal import Decimal
from urllib.parse import quote_plus

import pyodbc
import sqlalchemy as sa
from sqlalchemy import text

HOST = os.environ.get("TDS_HOST", "127.0.0.1")
PORT = os.environ.get("TDS_PORT", "1433")
USER = os.environ.get("TDS_USER", "sa")
PASS = os.environ.get("TDS_PASS", "")
MODE = os.environ.get("TDS_MODE", "tls")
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


def conn_str():
    base = (
        f"DRIVER={{ODBC Driver 18 for SQL Server}};"
        f"SERVER={HOST},{PORT};DATABASE=master;UID={USER};PWD={PASS};LoginTimeout=5;"
    )
    if MODE == "tls":
        return base + "Encrypt=yes;TrustServerCertificate=yes;"
    if MODE == "strict":
        return base + f"Encrypt=strict;ServerCertificate={CERT};HostNameInCertificate=localhost;"
    return base + "Encrypt=no;"


def make_engine(pool_size=10):
    url = f"mssql+pyodbc:///?odbc_connect={quote_plus(conn_str())}"
    return sa.create_engine(url, pool_size=pool_size, max_overflow=10)


print(f"=== Alembic + SQLAlchemy 2.x Torture Suite (mode={MODE}) ===")

tmp = tempfile.mkdtemp(prefix="tsql_lite_alembic_")
engine = make_engine()

try:
    alembic_dir = os.path.join(tmp, "migrations")
    versions_dir = os.path.join(alembic_dir, "versions")
    os.makedirs(versions_dir, exist_ok=True)

    ini_path = os.path.join(tmp, "alembic.ini")
    sa_url = f"mssql+pyodbc:///?odbc_connect={quote_plus(conn_str())}"
    with open(ini_path, "w") as f:
        f.write(
            f"[alembic]\nscript_location = {alembic_dir}\n"
            f"sqlalchemy.url = {sa_url.replace('%', '%%')}\n"
        )
    with open(os.path.join(alembic_dir, "script.py.mako"), "w") as f:
        f.write(
            '"""${message}\nRevision ID: ${up_revision}\nRevises: ${down_revision}\n"""\n'
            "from alembic import op\nimport sqlalchemy as sa\n\n"
            "revision = ${repr(up_revision)}\ndown_revision = ${repr(down_revision)}\n"
            "branch_labels = None\ndepends_on = None\n\n"
            "def upgrade():\n    ${upgrades if upgrades else 'pass'}\n\n"
            "def downgrade():\n    ${downgrades if downgrades else 'pass'}\n"
        )
    with open(os.path.join(alembic_dir, "env.py"), "w") as f:
        f.write(
            "from alembic import context\nfrom sqlalchemy import engine_from_config, pool\n"
            "config = context.config\n"
            "connectable = engine_from_config(config.get_section(config.config_ini_section), "
            "prefix='sqlalchemy.', poolclass=pool.NullPool)\n"
            "with connectable.connect() as connection:\n"
            "    context.configure(connection=connection, transaction_per_migration=True)\n"
            "    with context.begin_transaction():\n"
            "        context.run_migrations()\n"
            "    connection.commit()\n"
        )

    # Clean slate
    with engine.begin() as c:
        for stmt in [
            "IF OBJECT_ID('dbo.v_al_org_summary', 'V') IS NOT NULL DROP VIEW dbo.v_al_org_summary",
            "IF OBJECT_ID('dbo.al_order_items', 'U') IS NOT NULL DROP TABLE dbo.al_order_items",
            "IF OBJECT_ID('dbo.al_orders', 'U') IS NOT NULL DROP TABLE dbo.al_orders",
            "IF OBJECT_ID('dbo.al_users', 'U') IS NOT NULL DROP TABLE dbo.al_users",
            "IF OBJECT_ID('dbo.al_orgs', 'U') IS NOT NULL DROP TABLE dbo.al_orgs",
            "IF OBJECT_ID('dbo.alembic_version', 'U') IS NOT NULL DROP TABLE dbo.alembic_version",
            "IF OBJECT_ID('dbo.al_boom', 'U') IS NOT NULL DROP TABLE dbo.al_boom",
        ]:
            c.execute(text(stmt))

    # V1: relational schema with composite PK, FKs, unique constraint, decimal(18,4), server default
    with open(os.path.join(versions_dir, "0001_init.py"), "w") as f:
        f.write(
            '''"""init"""
from alembic import op
import sqlalchemy as sa

revision = "0001_init"
down_revision = None
branch_labels = None
depends_on = None

def upgrade():
    op.create_table(
        "al_orgs",
        sa.Column("id", sa.Integer, primary_key=True, autoincrement=False),
        sa.Column("slug", sa.Unicode(64), nullable=False, unique=True),
        sa.Column("name", sa.Unicode(128), nullable=False),
        sa.Column("active", sa.Boolean, nullable=False, server_default=sa.text("1")),
        schema="dbo",
    )
    op.create_table(
        "al_users",
        sa.Column("id", sa.Integer, primary_key=True, autoincrement=False),
        sa.Column("org_id", sa.Integer, sa.ForeignKey("dbo.al_orgs.id"), nullable=False),
        sa.Column("email", sa.Unicode(128), nullable=False),
        sa.Column("display_name", sa.Unicode(128), nullable=False),
        schema="dbo",
    )
    op.create_index("ix_al_users_org", "al_users", ["org_id"], schema="dbo")
    op.create_table(
        "al_orders",
        sa.Column("id", sa.Integer, primary_key=True, autoincrement=False),
        sa.Column("org_id", sa.Integer, sa.ForeignKey("dbo.al_orgs.id"), nullable=False),
        sa.Column("user_id", sa.Integer, sa.ForeignKey("dbo.al_users.id"), nullable=False),
        sa.Column("total", sa.Numeric(18, 4), nullable=False),
        sa.Column("payload", sa.UnicodeText, nullable=True),
        schema="dbo",
    )
    op.create_table(
        "al_order_items",
        sa.Column("order_id", sa.Integer, sa.ForeignKey("dbo.al_orders.id"), primary_key=True),
        sa.Column("line_no", sa.Integer, primary_key=True),
        sa.Column("sku", sa.String(64), nullable=False),
        sa.Column("amount", sa.Numeric(18, 4), nullable=False),
        schema="dbo",
    )

def downgrade():
    op.drop_table("al_order_items", schema="dbo")
    op.drop_table("al_orders", schema="dbo")
    op.drop_table("al_users", schema="dbo")
    op.drop_table("al_orgs", schema="dbo")
'''
        )

    # V2: alter table + self-referencing FK + view with LEFT JOIN + COALESCE + SUM
    with open(os.path.join(versions_dir, "0002_evolve.py"), "w") as f:
        f.write(
            '''"""evolve"""
from alembic import op
import sqlalchemy as sa

revision = "0002_evolve"
down_revision = "0001_init"
branch_labels = None
depends_on = None

def upgrade():
    op.add_column("al_users", sa.Column("manager_id", sa.Integer, nullable=True), schema="dbo")
    op.add_column("al_orgs", sa.Column("tier", sa.String(32), nullable=False, server_default=sa.text("'free'")), schema="dbo")
    op.create_foreign_key("fk_al_users_mgr", "al_users", "al_users", ["manager_id"], ["id"], source_schema="dbo", referent_schema="dbo")
    op.execute("""
        CREATE VIEW dbo.v_al_org_summary AS
        SELECT o.id AS org_id, o.slug, o.tier,
               COUNT(ord.id) AS order_count,
               COALESCE(SUM(ord.total), 0) AS revenue
        FROM dbo.al_orgs o
        LEFT JOIN dbo.al_orders ord ON ord.org_id = o.id
        GROUP BY o.id, o.slug, o.tier
    """)

def downgrade():
    op.execute("DROP VIEW dbo.v_al_org_summary")
    op.drop_constraint("fk_al_users_mgr", "al_users", schema="dbo", type_="foreignkey")
    op.execute("""
        DECLARE @df SYSNAME;
        SELECT @df = dc.name
        FROM sys.default_constraints dc
        JOIN sys.columns c ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id
        WHERE dc.parent_object_id = OBJECT_ID('dbo.al_orgs') AND c.name = 'tier';
        IF @df IS NOT NULL
        BEGIN
            DECLARE @drop_sql NVARCHAR(MAX) = N'ALTER TABLE dbo.al_orgs DROP CONSTRAINT ' + QUOTENAME(@df);
            EXEC sp_executesql @drop_sql;
        END
    """)
    op.drop_column("al_orgs", "tier", schema="dbo")
    op.drop_column("al_users", "manager_id", schema="dbo")
'''
        )

    def run_alembic(*args):
        r = subprocess.run(
            ["alembic", "-c", ini_path, *args],
            capture_output=True,
            text=True,
            check=False,
        )
        if r.returncode != 0:
            raise RuntimeError(f"alembic {' '.join(args)} failed:\nSTDOUT:\n{r.stdout}\nSTDERR:\n{r.stderr}")
        return r

    check("alembic_upgrade_head_v1_v2", lambda: run_alembic("upgrade", "head"))

    def verify_inspect():
        # Print raw tables for diagnosis
        with engine.connect() as c:
            raw_t = [r[0] for r in c.execute(text("SELECT name FROM sys.tables")).fetchall()]
            raw_is = [r[0] for r in c.execute(text("SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_TYPE='BASE TABLE'")).fetchall()]
            raw_v = [r[0] for r in c.execute(text("SELECT name FROM sys.views")).fetchall()]
        insp = sa.inspect(engine)
        tables = set(insp.get_table_names(schema="dbo"))
        for req in ("al_orgs", "al_users", "al_orders", "al_order_items", "alembic_version"):
            assert req in tables, f"missing table {req} in insp={tables} sys.tables={raw_t} info_schema={raw_is} views={raw_v}"
        views = set(insp.get_view_names(schema="dbo"))
        assert "v_al_org_summary" in views, f"missing view in {views}"
        oi_pk = set(insp.get_pk_constraint("al_order_items", schema="dbo")["constrained_columns"])
        assert oi_pk == {"order_id", "line_no"}, f"composite PK mismatch: {oi_pk}"
        user_cols = {c["name"] for c in insp.get_columns("al_users", schema="dbo")}
        assert "manager_id" in user_cols, f"missing manager_id in {user_cols}"
        fks = insp.get_foreign_keys("al_users", schema="dbo")
        # Check SQLAlchemy get_foreign_keys on al_users
        assert any(fk["referred_table"] == "al_users" for fk in fks), f"missing self-FK in {fks}"
        # Seed & query view
        with engine.begin() as c:
            c.execute(text("INSERT INTO dbo.al_orgs (id, slug, name) VALUES (1, N'acme', N'Acme Corp')"))
            c.execute(text("INSERT INTO dbo.al_users (id, org_id, email, display_name) VALUES (1, 1, N'a@x.com', N'Ada')"))
            c.execute(text("INSERT INTO dbo.al_users (id, org_id, email, display_name, manager_id) VALUES (2, 1, N'b@x.com', N'Bob', 1)"))
            c.execute(text("INSERT INTO dbo.al_orders (id, org_id, user_id, total, payload) VALUES (1, 1, 1, 19.9950, N'ok')"))
            row = c.execute(text("SELECT org_id, slug, tier, order_count, revenue FROM dbo.v_al_org_summary WHERE org_id = 1")).fetchone()
            assert row is not None and row[1] == "acme" and row[2] == "free" and row[3] == 1, f"bad view row: {row}"

    check("alembic_sqlalchemy_inspect_and_view", verify_inspect)

    # Transactional DDL rollback check: bad migration must NOT leave al_boom behind
    def tx_ddl_rollback():
        try:
            with engine.begin() as c:
                c.execute(text("CREATE TABLE dbo.al_boom (id INT PRIMARY KEY)"))
                c.execute(text("INSERT INTO dbo.al_boom (id) VALUES (1)"))
                c.execute(text("INSERT INTO dbo.al_boom (id) VALUES (1)"))  # PK 2627!
            raise AssertionError("expected PK violation")
        except sa.exc.IntegrityError:
            pass
        insp = sa.inspect(engine)
        assert "al_boom" not in insp.get_table_names(schema="dbo"), "rolled-back CREATE TABLE al_boom leaked!"

    check("alembic_tx_ddl_rollback_no_leak", tx_ddl_rollback)

    # Downgrade -1 -> Upgrade head round-trip
    def downgrade_and_reupgrade():
        with engine.begin() as c:
            c.execute(text("DELETE FROM dbo.al_orders"))
            c.execute(text("UPDATE dbo.al_users SET manager_id = NULL"))
            c.execute(text("DELETE FROM dbo.al_users"))
            c.execute(text("DELETE FROM dbo.al_orgs"))
        r = run_alembic("downgrade", "-1")
        with pyodbc.connect(conn_str(), autocommit=True) as fc:
            fresh_v = [r2[0] for r2 in fc.execute("SELECT name FROM sys.views").fetchall()]
        with engine.connect() as c:
            raw_v = [r2[0] for r2 in c.execute(text("SELECT name FROM sys.views")).fetchall()]
            ver = c.execute(text("SELECT version_num FROM dbo.alembic_version")).fetchall()
        assert "v_al_org_summary" not in fresh_v, f"downgrade did not drop view (fresh={fresh_v} pooled={raw_v} ver={ver})"
        assert "v_al_org_summary" not in raw_v, f"pooled conn saw stale view (fresh={fresh_v} pooled={raw_v} ver={ver})"
        insp = sa.inspect(engine)
        assert "manager_id" not in {c["name"] for c in insp.get_columns("al_users", schema="dbo")}
        run_alembic("upgrade", "head")
        with engine.connect() as c:
            raw_v2 = [r[0] for r in c.execute(text("SELECT name FROM sys.views")).fetchall()]
        assert "v_al_org_summary" in raw_v2, f"re-upgrade missing view (sys.views={raw_v2})"

    check("alembic_downgrade_minus1_and_reupgrade", downgrade_and_reupgrade)

    # 8-thread concurrency torture (inserts, PK 2627 conflicts, rollbacks, 60 KB UTF-8/emoji LOBs)
    def concurrency_torture():
        with engine.begin() as c:
            c.execute(text("INSERT INTO dbo.al_orgs (id, slug, name) VALUES (10, N'stress', N'Stress Co')"))
            c.execute(text("INSERT INTO dbo.al_users (id, org_id, email, display_name) VALUES (10, 10, N's@x.com', N'Stress')"))

        big_emoji = ("café🚀" * 10_000)[:50_000]

        def worker(wid):
            for k in range(10):
                oid = 1000 + wid * 100 + k
                try:
                    with engine.begin() as c:
                        c.execute(
                            text("INSERT INTO dbo.al_orders (id, org_id, user_id, total, payload) VALUES (:id, 10, 10, :tot, :p)"),
                            {"id": oid, "tot": Decimal("12.3456"), "p": big_emoji if k == 0 else f"w{wid}-{k}"},
                        )
                        if k % 3 == 0:
                            # intentional PK conflict inside tx — must keep tx alive
                            try:
                                c.execute(
                                    text("INSERT INTO dbo.al_orders (id, org_id, user_id, total) VALUES (:id, 10, 10, 1.0)"),
                                    {"id": oid},
                                )
                            except sa.exc.DBAPIError:
                                pass
                except Exception as e:
                    raise RuntimeError(f"worker {wid} iter {k} failed: {e}") from e
            # intentional rollback
            with engine.connect() as c:
                tx = c.begin()
                c.execute(
                    text("INSERT INTO dbo.al_orders (id, org_id, user_id, total) VALUES (:id, 10, 10, 999.0)"),
                    {"id": 9000 + wid},
                )
                tx.rollback()

        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
            futs = [ex.submit(worker, w) for w in range(8)]
            for f in futs:
                f.result()

        with engine.connect() as c:
            cnt = c.execute(text("SELECT COUNT(*) FROM dbo.al_orders WHERE org_id = 10")).scalar()
            assert cnt == 80, f"expected 80 committed orders, got {cnt}"
            rolled = c.execute(text("SELECT COUNT(*) FROM dbo.al_orders WHERE id >= 9000")).scalar()
            assert rolled == 0, f"expected 0 rolled-back orders, got {rolled}"

    check("alembic_8_thread_concurrency_and_50kb_emoji", concurrency_torture)

finally:
    engine.dispose()
    shutil.rmtree(tmp, ignore_errors=True)

print(f"SUMMARY (alembic_torture/{MODE}): {passed} passed, {len(failures)} failed")
if failures:
    sys.exit(1)
