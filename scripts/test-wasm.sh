#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROFILE="${WASM_PROFILE:-release-wasm}"
cd "${REPO_ROOT}"

WB_VER="$(awk '/^name = "wasm-bindgen"$/{f=1; next} f && /^version =/{gsub(/"/,"",$3); print $3; exit}' Cargo.lock)"
if ! command -v wasm-bindgen >/dev/null 2>&1; then
  echo "error: wasm-bindgen CLI not found. Install it with:" >&2
  echo "  cargo install wasm-bindgen-cli --version ${WB_VER} --locked" >&2
  exit 1
fi
if ! command -v node >/dev/null 2>&1; then
  echo "error: node not found in PATH" >&2
  exit 1
fi

OUT_DIR="$(mktemp -d)"
trap 'rm -rf "${OUT_DIR}"' EXIT

if [[ "${PROFILE}" == "release-wasm" ]]; then
  cargo build -p tsql-lite-wasm --target wasm32-unknown-unknown --profile release-wasm
  WASM_IN="target/wasm32-unknown-unknown/release-wasm/tsql_lite_wasm.wasm"
else
  cargo build -p tsql-lite-wasm --target wasm32-unknown-unknown --release
  WASM_IN="target/wasm32-unknown-unknown/release/tsql_lite_wasm.wasm"
fi

wasm-bindgen --target nodejs --out-dir "${OUT_DIR}" "${WASM_IN}"
ls -lh "${OUT_DIR}/tsql_lite_wasm_bg.wasm" "${OUT_DIR}/tsql_lite_wasm.js"
node tests/wasm/smoke.mjs "${OUT_DIR}"
