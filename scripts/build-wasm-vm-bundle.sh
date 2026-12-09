#!/usr/bin/env bash
#
# build-wasm-vm-bundle.sh — produce the unkernel loader bundle a nano wasm-vm worker loads.
#
# A wasm-vm worker boots an unkernel (Linux-in-WASM) guest from two inputs: the raw
# kernel wasm (shipped in the unkernel npm package as dist/unkernel.wasm) and a
# single self-contained JS "bundle" that defines globalThis.createKernel. nano
# runs that bundle as a classic script in a V8 isolate (no module loader), so it
# must be one flat IIFE with every import inlined and no top-level import/export
# or await.
#
# This script builds that bundle from the unkernel package with a pinned esbuild,
# so the artifact is reproducible instead of a hand-made one-off. The bundle
# (~1.5 MB) and the kernel wasm (~12 MB) are NOT committed to this repo — they
# come from the unkernel release; this recipe is what turns them into the input
# nano loads.
#
# Usage:
#   scripts/build-wasm-vm-bundle.sh <unkernel-package-dir> [output.js]
#
#   <unkernel-package-dir>  directory of an unpacked unkernel npm package
#                           (must contain dist/web.mjs and dist/unkernel.wasm)
#   [output.js]             bundle output path (default:
#                           <unkernel-package-dir>/unkernel.bundle.fetch.js)
#
# Requirements: node + npx on PATH. esbuild and web-streams-polyfill are fetched
# at pinned versions via npx/npm if not already present.
set -euo pipefail

# Pinned so the bundle is byte-stable across runs. Bump deliberately, not drift.
ESBUILD_VERSION="0.24.2"
WEB_STREAMS_POLYFILL_VERSION="4.2.0"

if [[ $# -lt 1 || $# -gt 2 ]]; then
  grep '^#' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi

PKG_DIR="$1"
OUT="${2:-$PKG_DIR/unkernel.bundle.fetch.js}"
# esbuild runs from inside $PKG_DIR (its entry imports ./dist/web.mjs), so a
# relative --outfile would land in the package dir, not where the caller asked.
# Absolutize against the invoking cwd.
case "$OUT" in /*) ;; *) OUT="$PWD/$OUT" ;; esac

if [[ ! -f "$PKG_DIR/dist/web.mjs" ]]; then
  echo "error: $PKG_DIR/dist/web.mjs not found — not an unkernel package dir" >&2
  exit 1
fi
if [[ ! -f "$PKG_DIR/dist/unkernel.wasm" ]]; then
  echo "warning: $PKG_DIR/dist/unkernel.wasm not found — bundle builds, but a tab" >&2
  echo "         worker also needs the kernel wasm at run time." >&2
fi

# web-streams-polyfill supplies the WHATWG streams unkernel's fetch path needs;
# unkernel does not vendor them. Install into the package dir if missing.
if [[ ! -d "$PKG_DIR/node_modules/web-streams-polyfill" ]]; then
  echo "installing web-streams-polyfill@$WEB_STREAMS_POLYFILL_VERSION into $PKG_DIR ..." >&2
  ( cd "$PKG_DIR" && npm install --no-save "web-streams-polyfill@$WEB_STREAMS_POLYFILL_VERSION" >&2 )
fi

# The bundle entry (scripts/wasm-vm-bundle-entry.mjs) is the canonical source. It
# imports `./dist/web.mjs`, so it must build from inside the package dir; copy it
# in next to dist/ rather than keep a second copy in sync here.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENTRY="$PKG_DIR/_entry_fetch.mjs"
cp "$SCRIPT_DIR/wasm-vm-bundle-entry.mjs" "$ENTRY"

echo "building bundle with esbuild@$ESBUILD_VERSION ..." >&2
( cd "$PKG_DIR" && npx --yes "esbuild@$ESBUILD_VERSION" \
    "$(basename "$ENTRY")" --bundle --format=iife --outfile="$OUT" >&2 )

echo "wrote $OUT ($(wc -c < "$OUT") bytes)"
