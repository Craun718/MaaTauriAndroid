#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ABI="${1:-arm64-v8a}"
BACKEND="${2:-onnx}"
case "${ABI}" in
  arm64-v8a) RUST_TARGET="aarch64" ;;
  x86_64) RUST_TARGET="x86_64" ;;
  *)
    echo "error: unsupported ABI: ${ABI}" >&2
    exit 2
    ;;
esac

echo "==> MaaTauriAndroid setup"
echo

python3 "${SCRIPT_DIR}/build_maafw.py" --abi "${ABI}" --backend "${BACKEND}"
echo
"${SCRIPT_DIR}/fetch-maafw.sh" "${ABI}"
echo

echo "==> Resource projects are selected by the resource APK jobs in CI."
echo "==> CI clones each pinned project and builds its runtime."

echo
echo "==> Setup complete. Build the APK with:"
echo "    MTA_INFERENCE_BACKEND=${BACKEND} pnpm tauri android build --target ${RUST_TARGET} --apk"
