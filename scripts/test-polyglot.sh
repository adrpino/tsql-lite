#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# Unified Dockerized polyglot driver compatibility runner:
#   ./scripts/test-polyglot.sh [node|go|python|all]
#
# Runs each driver inside an ephemeral --rm container against tsql-lite-server
# and cleans up all temporary files and server PIDs on exit.

TARGET="${1:-all}"
PORT="${TSQL_LITE_POLYGLOT_PORT:-14633}"
PASSWORD="${TSQL_LITE_POLYGLOT_PASSWORD:-PolyTest!2026}"
BIN_PATH="${TSQL_LITE_BIN:-$REPO_ROOT/target/debug/tsql-lite-server}"

NODE_IMAGE="${NODE_IMAGE:-node:22-slim}"
GO_IMAGE="${GO_IMAGE:-golang:1.23-bookworm}"
PY_IMAGE="${PY_IMAGE:-python:3.12-slim-bookworm}"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tsql_lite_polyglot.XXXXXX")"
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

openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$TMP_DIR/server.key" \
    -out "$TMP_DIR/server.crt" \
    -days 1 \
    -subj "/CN=localhost" \
    -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" >/dev/null 2>&1

PLAIN_PORT=$((PORT + 1))

RUST_LOG="${RUST_LOG:-warn}" "$BIN_PATH" \
    --memory --tls-cert "$TMP_DIR/server.crt" --tls-key "$TMP_DIR/server.key" \
    --host 0.0.0.0 --port "$PORT" -u sa -P "$PASSWORD" -d master >"$TMP_DIR/tls.log" 2>&1 &
TLS_PID=$!
wait_for_port "$PORT"

RUST_LOG="${RUST_LOG:-warn}" "$BIN_PATH" \
    --memory --no-tls --host 0.0.0.0 --port "$PLAIN_PORT" \
    -u sa -P "$PASSWORD" -d master >"$TMP_DIR/plain.log" 2>&1 &
PLAIN_PID=$!
wait_for_port "$PLAIN_PORT"

OVERALL=0

run_node() {
    for mode in tls plain; do
        local p="$PORT"
        [ "$mode" = "plain" ] && p="$PLAIN_PORT"
        "$RUNTIME" run --rm \
            ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
            -v "$REPO_ROOT/tests/driver_compat/node:/src:ro" \
            -w /work \
            -e TDS_HOST="$TARGET_HOST" -e TDS_PORT="$p" \
            -e TDS_USER=sa -e TDS_PASS="$PASSWORD" -e TDS_MODE="$mode" \
            "$NODE_IMAGE" \
            bash -c 'cp -r /src/. /work/ && npm install --silent --no-audit --no-fund && node tedious_compat.mjs' \
            || OVERALL=1
    done
}

run_go() {
    "$RUNTIME" run --rm \
        ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
        -v "$REPO_ROOT/tests/driver_compat/go:/src:ro" \
        -v "$TMP_DIR/server.crt:/lib/server.pem:ro" \
        -w /work \
        -e TDS_HOST="$TARGET_HOST" -e TDS_TLS_PORT="$PORT" -e TDS_PLAIN_PORT="$PLAIN_PORT" \
        -e TDS_USER=sa -e TDS_PASS="$PASSWORD" -e TDS_CERT=/lib/server.pem \
        "$GO_IMAGE" \
        bash -c '
          set -euo pipefail
          cp -r /src/. /work/
          go mod tidy
          RC=0
          for mode in tls strict plain; do
            p="$TDS_TLS_PORT"
            [ "$mode" = "plain" ] && p="$TDS_PLAIN_PORT"
            TDS_PORT="$p" TDS_MODE="$mode" go run . || RC=1
          done
          exit "$RC"
        ' || OVERALL=1
}

run_python() {
    "$RUNTIME" run --rm \
        ${HOST_GATEWAY_ARG[@]+"${HOST_GATEWAY_ARG[@]}"} \
        -v "$REPO_ROOT/tests/driver_compat/python:/src:ro" \
        -v "$TMP_DIR/server.crt:/lib/server.crt:ro" \
        -e TDS_HOST="$TARGET_HOST" -e TDS_TLS_PORT="$PORT" -e TDS_PLAIN_PORT="$PLAIN_PORT" \
        -e TDS_USER=sa -e TDS_PASS="$PASSWORD" -e TDS_CERT=/lib/server.crt \
        "$PY_IMAGE" \
        bash -c '
          set -euo pipefail
          apt-get update -qq >/dev/null
          DEBIAN_FRONTEND=noninteractive apt-get install -y -qq curl gnupg unixodbc unixodbc-dev >/dev/null
          curl -fsSL https://packages.microsoft.com/keys/microsoft.asc | gpg --dearmor -o /usr/share/keyrings/microsoft-prod.gpg
          echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/microsoft-prod.gpg] https://packages.microsoft.com/debian/12/prod bookworm main" > /etc/apt/sources.list.d/mssql-release.list
          apt-get update -qq >/dev/null
          ACCEPT_EULA=Y DEBIAN_FRONTEND=noninteractive apt-get install -y -qq msodbcsql18 >/dev/null
          pip install --quiet --no-cache-dir pyodbc sqlalchemy
          RC=0
          for mode in tls strict plain; do
            p="$TDS_TLS_PORT"
            [ "$mode" = "plain" ] && p="$TDS_PLAIN_PORT"
            TDS_PORT="$p" TDS_MODE="$mode" python3 /src/pyodbc_compat.py || RC=1
          done
          exit "$RC"
        ' || OVERALL=1
}

case "$TARGET" in
    node) run_node ;;
    go) run_go ;;
    python) run_python ;;
    all)
        run_node
        run_go
        run_python
        ;;
    *)
        echo "Usage: $0 [node|go|python|all]" >&2
        exit 2
        ;;
esac

exit "$OVERALL"
