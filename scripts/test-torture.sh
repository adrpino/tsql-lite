#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# Torture-test runner:
#   ./scripts/test-torture.sh [alembic|flyway|efcore|ergonomics|all]
#
# Runs real Alembic + SQLAlchemy, Flyway CLI, EF Core 8, and --init-sql/env-var
# ergonomics tests in ephemeral Docker containers against tsql-lite-server.

TARGET="${1:-all}"
PORT="${TSQL_LITE_TORTURE_PORT:-14733}"
PASSWORD="${TSQL_LITE_TORTURE_PASSWORD:-Torture!2026}"
BIN_PATH="${TSQL_LITE_BIN:-$REPO_ROOT/target/debug/tsql-lite-server}"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tsql_lite_torture.XXXXXX")"
TLS_PID=""
PLAIN_PID=""
RUNTIME=""

if command -v docker >/dev/null 2>&1; then
    RUNTIME="docker"
elif command -v podman >/dev/null 2>&1; then
    RUNTIME="podman"
else
    echo "Error: neither docker nor podman found." >&2
    exit 1
fi

cleanup() {
    [ -n "$PLAIN_PID" ] && { kill "$PLAIN_PID" 2>/dev/null || true; wait "$PLAIN_PID" 2>/dev/null || true; }
    [ -n "$TLS_PID" ] && { kill "$TLS_PID" 2>/dev/null || true; wait "$TLS_PID" 2>/dev/null || true; }
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

if [ ! -x "$BIN_PATH" ]; then
    echo "Building tsql-lite-server..."
    cargo build -p tsql-lite-server --bin tsql-lite-server
fi

wait_for_port() {
    local p="$1"
    for _ in $(seq 1 50); do
        if nc -z 127.0.0.1 "$p" >/dev/null 2>&1; then return 0; fi
        sleep 0.2
    done
    echo "Error: server did not listen on port $p" >&2
    return 1
}

HOST_GATEWAY_ARG=()
TARGET_HOST="host.docker.internal"
if [ "$(uname -s)" = "Linux" ]; then
    HOST_GATEWAY_ARG=(--add-host=host.docker.internal:host-gateway)
fi

mkdir -p "$TMP_DIR/init_sql"
cat >"$TMP_DIR/init_sql/01_seed.sql" <<'EOF'
CREATE TABLE dbo.InitSeed (Id INT PRIMARY KEY, Name NVARCHAR(50) NOT NULL);
GO
INSERT INTO dbo.InitSeed (Id, Name) VALUES (1, N'from_init_sql');
GO
EOF

openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$TMP_DIR/server.key" -out "$TMP_DIR/server.crt" \
    -days 1 -subj "/CN=localhost" \
    -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" >/dev/null 2>&1

PLAIN_PORT=$((PORT + 1))

# Exercise env-var configuration (MSSQL_SA_PASSWORD, TSQL_LITE_MEMORY, TSQL_LITE_INIT_SQL)
MSSQL_SA_PASSWORD="$PASSWORD" TSQL_LITE_MEMORY=true TSQL_LITE_INIT_SQL="$TMP_DIR/init_sql" \
TSQL_LITE_HOST=0.0.0.0 TSQL_LITE_PORT="$PORT" \
RUST_LOG="${RUST_LOG:-warn}" "$BIN_PATH" \
    --tls-cert "$TMP_DIR/server.crt" --tls-key "$TMP_DIR/server.key" \
    >"$TMP_DIR/tls.log" 2>&1 &
TLS_PID=$!
wait_for_port "$PORT"

MSSQL_SA_PASSWORD="$PASSWORD" TSQL_LITE_MEMORY=1 TSQL_LITE_NO_TLS=yes \
TSQL_LITE_HOST=0.0.0.0 TSQL_LITE_PORT="$PLAIN_PORT" \
RUST_LOG="${RUST_LOG:-warn}" "$BIN_PATH" \
    >"$TMP_DIR/plain.log" 2>&1 &
PLAIN_PID=$!
wait_for_port "$PLAIN_PORT"

OVERALL=0

run_ergonomics() {
    echo "=== Env-var + --init-sql ergonomics check ==="
    "$RUNTIME" run --rm \
        ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
        -e TDS_HOST="$TARGET_HOST" -e TDS_PORT="$PORT" -e TDS_PASS="$PASSWORD" \
        python:3.12-slim-bookworm \
        bash -c '
          set -euo pipefail
          apt-get update -qq >/dev/null
          DEBIAN_FRONTEND=noninteractive apt-get install -y -qq curl gnupg unixodbc unixodbc-dev >/dev/null
          curl -fsSL https://packages.microsoft.com/keys/microsoft.asc | gpg --batch --yes --dearmor -o /usr/share/keyrings/microsoft-prod.gpg
          echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/microsoft-prod.gpg] https://packages.microsoft.com/debian/12/prod bookworm main" > /etc/apt/sources.list.d/mssql-release.list
          apt-get update -qq >/dev/null
          ACCEPT_EULA=Y DEBIAN_FRONTEND=noninteractive apt-get install -y -qq msodbcsql18 >/dev/null
          pip install --quiet --no-cache-dir pyodbc
          python3 - <<PY
import os, pyodbc
c = pyodbc.connect("DRIVER={ODBC Driver 18 for SQL Server};SERVER=" + os.environ["TDS_HOST"] + "," + os.environ["TDS_PORT"] + ";DATABASE=master;UID=sa;PWD=" + os.environ["TDS_PASS"] + ";Encrypt=yes;TrustServerCertificate=yes;")
row = c.execute("SELECT Id, Name FROM dbo.InitSeed").fetchone()
assert tuple(row) == (1, "from_init_sql"), str(row)
print("  PASS [env_var_mssql_sa_password_and_init_sql_dir]")
PY
        ' || OVERALL=1
}

run_alembic() {
    "$RUNTIME" run --rm \
        ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
        -v "$REPO_ROOT/tests/driver_compat/python:/src:ro" \
        -v "$TMP_DIR/server.crt:/lib/server.crt:ro" \
        -e TDS_HOST="$TARGET_HOST" -e TDS_PORT="$PORT" \
        -e TDS_USER=sa -e TDS_PASS="$PASSWORD" -e TDS_MODE=tls -e TDS_CERT=/lib/server.crt \
        python:3.12-slim-bookworm \
        bash -c '
          set -euo pipefail
          apt-get update -qq >/dev/null
          DEBIAN_FRONTEND=noninteractive apt-get install -y -qq curl gnupg unixodbc unixodbc-dev >/dev/null
          curl -fsSL https://packages.microsoft.com/keys/microsoft.asc | gpg --batch --yes --dearmor -o /usr/share/keyrings/microsoft-prod.gpg
          echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/microsoft-prod.gpg] https://packages.microsoft.com/debian/12/prod bookworm main" > /etc/apt/sources.list.d/mssql-release.list
          apt-get update -qq >/dev/null
          ACCEPT_EULA=Y DEBIAN_FRONTEND=noninteractive apt-get install -y -qq msodbcsql18 >/dev/null
          pip install --quiet --no-cache-dir pyodbc sqlalchemy alembic
          python3 /src/alembic_torture.py
        ' || OVERALL=1
}

run_flyway() {
    echo "=== Flyway CLI Torture Suite ==="
    "$RUNTIME" run --rm \
        ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
        -v "$REPO_ROOT/tests/driver_compat/flyway/sql:/flyway/sql:ro" \
        flyway/flyway:10 \
        -url="jdbc:sqlserver://${TARGET_HOST}:${PORT};databaseName=master;encrypt=true;trustServerCertificate=true;" \
        -user=sa -password="$PASSWORD" \
        -baselineOnMigrate=true \
        -baselineVersion=0 \
        -validateOnMigrate=true \
        migrate info validate || OVERALL=1
}

run_efcore() {
    "$RUNTIME" run --rm \
        ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
        -v "$REPO_ROOT/tests/driver_compat/efcore_torture:/src:ro" \
        -w /work \
        mcr.microsoft.com/dotnet/sdk:8.0 \
        bash -c 'cp -r /src/. /work/ && dotnet run --configuration Release -- "$1"' \
        _ "Server=${TARGET_HOST},${PORT};Database=master;User Id=sa;Password=${PASSWORD};Encrypt=True;TrustServerCertificate=True;MultipleActiveResultSets=True;" \
        || OVERALL=1
}

case "$TARGET" in
    ergonomics) run_ergonomics ;;
    alembic) run_alembic ;;
    flyway) run_flyway ;;
    efcore) run_efcore ;;
    all)
        run_ergonomics
        run_alembic
        run_flyway
        run_efcore
        ;;
    *)
        echo "Usage: $0 [ergonomics|alembic|flyway|efcore|all]" >&2
        exit 2
        ;;
esac

exit "$OVERALL"
