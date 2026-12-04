#!/usr/bin/env bash
#
# wasm-vm-setup.sh — one-shot: check deps, build the loader bundle, fetch a distro.
#
# Chains wasm-vm-doctor.sh -> build-wasm-vm-bundle.sh -> fetch-wasm-vm-distro.sh
# and prints the absolute paths to paste into a manifest. Does not write a
# manifest or start nano.
#
# Usage:
#   scripts/wasm-vm-setup.sh <unkernel-package-dir> [distro-name] [out-dir]
#
#   <unkernel-package-dir>  unpacked unkernel npm package (dist/unkernel.wasm, dist/web.mjs)
#   [distro-name]           distro to fetch (default: alpine; "" to skip)
#   [out-dir]               where to write bundle/erofs (default: current directory)
set -euo pipefail

if [[ $# -lt 1 || $# -gt 3 ]]; then
  grep '^#' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi
PKG="$1"
DISTRO="${2:-alpine}"
OUT_DIR="${3:-$PWD}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

mkdir -p "$OUT_DIR"
KERNEL="$PKG/dist/unkernel.wasm"
BUNDLE="$OUT_DIR/unkernel.bundle.fetch.js"

"$HERE/wasm-vm-doctor.sh" "$PKG"

echo >&2
"$HERE/build-wasm-vm-bundle.sh" "$PKG" "$BUNDLE"

EROFS=""
if [[ -n "$DISTRO" ]]; then
  echo >&2
  EROFS="$OUT_DIR/$DISTRO.erofs"
  "$HERE/fetch-wasm-vm-distro.sh" "$PKG" "$DISTRO" "$EROFS"
fi

echo
echo "manifest paths:"
echo "  kernel: $KERNEL"
echo "  bundle: $BUNDLE"
[[ -n "$EROFS" ]] && echo "  distro: $EROFS"
