#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# Dockerized mssql-jdbc compatibility runner against tsql-lite-server.
# Builds nothing with Maven/Gradle: runs plain javac/java inside an ephemeral
# eclipse-temurin:17-jdk container and cleans up all temporary resources on exit.

JDK_IMAGE="${JDK_IMAGE:-eclipse-temurin:17-jdk}"
MSSQL_JDBC_VERSION="${MSSQL_JDBC_VERSION:-12.8.1.jre11}"
MSSQL_JDBC_URL="https://repo1.maven.org/maven2/com/microsoft/sqlserver/mssql-jdbc/${MSSQL_JDBC_VERSION}/mssql-jdbc-${MSSQL_JDBC_VERSION}.jar"
PORT="${TSQL_LITE_JDBC_PORT:-14533}"
PASSWORD="${TSQL_LITE_JDBC_PASSWORD:-JdbcTest!2026}"
BIN_PATH="${TSQL_LITE_BIN:-$REPO_ROOT/target/debug/tsql-lite-server}"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tsql_lite_jdbc.XXXXXX")"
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
    if [ -n "$PLAIN_PID" ]; then
        kill "$PLAIN_PID" 2>/dev/null || true
        wait "$PLAIN_PID" 2>/dev/null || true
    fi
    if [ -n "$TLS_PID" ]; then
        kill "$TLS_PID" 2>/dev/null || true
        wait "$TLS_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

if [ ! -x "$BIN_PATH" ]; then
    echo "Building tsql-lite-server..."
    cargo build -p tsql-lite-server --bin tsql-lite-server
fi

JAR_PATH="$TMP_DIR/mssql-jdbc-${MSSQL_JDBC_VERSION}.jar"
if [ -n "${MSSQL_JDBC_JAR:-}" ] && [ -f "$MSSQL_JDBC_JAR" ]; then
    cp "$MSSQL_JDBC_JAR" "$JAR_PATH"
else
    echo "Downloading mssql-jdbc ${MSSQL_JDBC_VERSION}..."
    curl -fsSL "$MSSQL_JDBC_URL" -o "$JAR_PATH"
fi

wait_for_port() {
    local p="$1"
    for _ in $(seq 1 50); do
        if nc -z 127.0.0.1 "$p" >/dev/null 2>&1; then
            return 0
        fi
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

run_jdbc() {
    local mode="$1"
    local port="$2"
    "$RUNTIME" run --rm \
        ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
        -v "$REPO_ROOT/tests/driver_compat/java:/src:ro" \
        -v "$JAR_PATH:/lib/mssql-jdbc.jar:ro" \
        -v "$TMP_DIR/server.crt:/lib/server.crt:ro" \
        -v "$TMP_DIR/classes:/classes" \
        "$JDK_IMAGE" \
        bash -c 'javac -cp /lib/mssql-jdbc.jar -d /classes /src/JdbcCompat.java && java -Djdbc.host="$1" -Djdbc.port="$2" -Djdbc.user=sa -Djdbc.pass="$3" -Djdbc.mode="$4" -cp /classes:/lib/mssql-jdbc.jar JdbcCompat' \
        _ "$TARGET_HOST" "$port" "$PASSWORD" "$mode"
}

mkdir -p "$TMP_DIR/classes"

openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$TMP_DIR/server.key" \
    -out "$TMP_DIR/server.crt" \
    -days 1 \
    -subj "/CN=localhost" \
    -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" >/dev/null 2>&1

OVERALL=0

echo "Starting tsql-lite-server (TLS) on 0.0.0.0:${PORT}..."
RUST_LOG="${RUST_LOG:-warn}" "$BIN_PATH" \
    --memory --tls-cert "$TMP_DIR/server.crt" --tls-key "$TMP_DIR/server.key" \
    --host 0.0.0.0 --port "$PORT" \
    -u sa -P "$PASSWORD" -d master >"$TMP_DIR/tls.log" 2>&1 &
TLS_PID=$!
wait_for_port "$PORT"

run_jdbc "tls" "$PORT" || OVERALL=1
run_jdbc "strict" "$PORT" || OVERALL=1

PLAIN_PORT=$((PORT + 1))
echo "Starting tsql-lite-server (--no-tls) on 0.0.0.0:${PLAIN_PORT}..."
RUST_LOG="${RUST_LOG:-warn}" "$BIN_PATH" \
    --memory --no-tls --host 0.0.0.0 --port "$PLAIN_PORT" \
    -u sa -P "$PASSWORD" -d master >"$TMP_DIR/plain.log" 2>&1 &
PLAIN_PID=$!
wait_for_port "$PLAIN_PORT"

run_jdbc "plain" "$PLAIN_PORT" || OVERALL=1

exit "$OVERALL"
