#!/usr/bin/env bash
set -euo pipefail

# Generic remote Windows ODBC verification harness.
# Runs tests/driver_compat/windows_odbc_suite.ps1 (and optional x64 SQLCMD)
# on a Windows host reachable over SSH against a local tsql-lite-server instance.
#
# Required environment variables:
#   WIN_SSH_TARGET        SSH target, e.g. user@windows-host
#   SERVER_HOST_FOR_WIN   Address the Windows host uses to reach this machine
#
# Optional environment variables:
#   WIN_SSH_BIND_IP       Local IP passed to `ssh -b` / `scp -o BindAddress=`
#   WIN_POWERSHELL        PowerShell executable on Windows
#                         (default: C:\Windows\SysWOW64\WindowsPowerShell\v1.0\powershell.exe
#                         for x86 ODBC drivers on Windows ARM64/x64)
#   WIN_SQLCMD            Path to x64 SQLCMD.EXE on Windows (empty to skip)
#   WIN_REMOTE_DIR        Temp directory on Windows (default: C:/temp/tsql-lite-odbc)
#   WIN_VM_START_CMD      Optional shell command to start a stopped Windows VM before polling SSH
#   TSQL_LITE_BIN         Path to tsql-lite-server binary (default: builds target/debug/tsql-lite-server)
#   TSQL_LITE_TEST_PORT   Starting port for TLS/no-TLS runs (default: 14340)
#   TSQL_LITE_TEST_USER   SQL auth username (default: sa)
#   TSQL_LITE_TEST_PASS   SQL auth password (default: generated per run)

if [ -z "${WIN_SSH_TARGET:-}" ] || [ -z "${SERVER_HOST_FOR_WIN:-}" ]; then
    cat >&2 <<'EOF'
Usage:
  WIN_SSH_TARGET=user@host SERVER_HOST_FOR_WIN=<reachable-ip> ./scripts/test-windows-odbc.sh

Optional env vars:
  WIN_SSH_BIND_IP, WIN_POWERSHELL, WIN_SQLCMD, WIN_REMOTE_DIR,
  WIN_VM_START_CMD, TSQL_LITE_BIN, TSQL_LITE_TEST_PORT,
  TSQL_LITE_TEST_USER, TSQL_LITE_TEST_PASS
EOF
    exit 2
fi

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

WIN_POWERSHELL="${WIN_POWERSHELL:-C:\\Windows\\SysWOW64\\WindowsPowerShell\\v1.0\\powershell.exe}"
WIN_SQLCMD="${WIN_SQLCMD:-C:\\Program Files\\Microsoft SQL Server\\Client SDK\\ODBC\\170\\Tools\\Binn\\SQLCMD.EXE}"
WIN_REMOTE_DIR="${WIN_REMOTE_DIR:-C:/temp/tsql-lite-odbc}"
WIN_REMOTE_DIR_WIN="${WIN_REMOTE_DIR//\//\\}"
BASE_PORT="${TSQL_LITE_TEST_PORT:-14340}"
TEST_USER="${TSQL_LITE_TEST_USER:-sa}"
PASSWORD="${TSQL_LITE_TEST_PASS:-TsqlLite$(date +%s)!}"
BIN="${TSQL_LITE_BIN:-}"

SSH_OPTS=(-o ConnectTimeout=5 -o BatchMode=yes -o StrictHostKeyChecking=accept-new)
SCP_OPTS=(-o ConnectTimeout=5 -o BatchMode=yes -o StrictHostKeyChecking=accept-new)
if [ -n "${WIN_SSH_BIND_IP:-}" ]; then
    SSH_OPTS+=(-b "$WIN_SSH_BIND_IP")
    SCP_OPTS+=(-o "BindAddress=${WIN_SSH_BIND_IP}")
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tsql_lite_win_odbc_XXXXXX")"
SERVER_PID=""

cleanup() {
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

if [ -z "$BIN" ]; then
    echo "1/4 Building tsql-lite-server (debug)..."
    cargo build -p tsql-lite-server --bin tsql-lite-server
    BIN="$REPO_ROOT/target/debug/tsql-lite-server"
else
    BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
    echo "1/4 Using provided binary: $BIN"
fi

if [ ! -x "$BIN" ]; then
    echo "Error: tsql-lite-server binary not found or not executable: $BIN" >&2
    exit 1
fi

echo "2/4 Checking SSH connectivity to $WIN_SSH_TARGET..."
if [ -n "${WIN_VM_START_CMD:-}" ]; then
    if ! ssh "${SSH_OPTS[@]}" "$WIN_SSH_TARGET" "hostname" >/dev/null 2>&1; then
        bash -c "$WIN_VM_START_CMD" >/dev/null 2>&1 &
    fi
fi

SSH_OK=false
for attempt in $(seq 1 30); do
    if ssh "${SSH_OPTS[@]}" "$WIN_SSH_TARGET" "hostname" >/dev/null 2>&1; then
        SSH_OK=true
        break
    fi
    sleep 2
done
if [ "$SSH_OK" != true ]; then
    echo "Error: Could not reach $WIN_SSH_TARGET over SSH." >&2
    exit 1
fi

ssh "${SSH_OPTS[@]}" "$WIN_SSH_TARGET" \
    "powershell -NoProfile -Command \"New-Item -ItemType Directory -Force -Path '${WIN_REMOTE_DIR_WIN}' | Out-Null\"" >/dev/null
scp "${SCP_OPTS[@]}" "$REPO_ROOT/tests/driver_compat/windows_odbc_suite.ps1" \
    "${WIN_SSH_TARGET}:${WIN_REMOTE_DIR}/windows_odbc_suite.ps1" >/dev/null

run_mode() {
    local mode="$1"
    local port="$2"
    local tls_flag="$3"
    local log="$TMP_DIR/${mode}.log"

    echo "3/4 Running mode=$mode on ${SERVER_HOST_FOR_WIN}:${port}..."
    (cd "$TMP_DIR" && RUST_LOG="${RUST_LOG:-warn}" "$BIN" \
        --memory $tls_flag --host 0.0.0.0 --port "$port" \
        -u "$TEST_USER" -P "$PASSWORD" -d master >"$log" 2>&1) &
    SERVER_PID=$!

    for attempt in $(seq 1 30); do
        if nc -z 127.0.0.1 "$port" >/dev/null 2>&1; then
            break
        fi
        sleep 0.2
    done

    local rc=0
    ssh "${SSH_OPTS[@]}" "$WIN_SSH_TARGET" \
        "\"${WIN_POWERSHELL}\" -NoProfile -ExecutionPolicy Bypass -File \"${WIN_REMOTE_DIR_WIN}\\windows_odbc_suite.ps1\" -HostAddr ${SERVER_HOST_FOR_WIN} -Port ${port} -User \"${TEST_USER}\" -Password \"${PASSWORD}\" -ServerMode ${mode}" \
        || rc=$?

    if [ -n "$WIN_SQLCMD" ]; then
        local sqlcmd_enc=""
        if [ "$mode" = "tls" ]; then
            sqlcmd_enc="-N"
        fi
        ssh "${SSH_OPTS[@]}" "$WIN_SSH_TARGET" \
            "\"${WIN_SQLCMD}\" -S ${SERVER_HOST_FOR_WIN},${port} -U \"${TEST_USER}\" -P \"${PASSWORD}\" ${sqlcmd_enc} -C -l 5 -b -Q \"SELECT 42 AS x64_ok\"" \
            || rc=$?
    fi

    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
    SERVER_PID=""
    rm -f "$TMP_DIR/tls_cert.pem" "$TMP_DIR/tls_key.pem"

    if [ "$rc" -ne 0 ]; then
        echo "--- Server log ($mode) ---" >&2
        tail -n 40 "$log" >&2 || true
    fi
    return "$rc"
}

OVERALL=0
run_mode "tls" "$BASE_PORT" "--tls-gen" || OVERALL=1
run_mode "no-tls" "$((BASE_PORT + 1))" "--no-tls" || OVERALL=1

echo "4/4 Done (exit=$OVERALL)."
exit "$OVERALL"
