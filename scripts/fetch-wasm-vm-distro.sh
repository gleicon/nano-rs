#!/usr/bin/env bash
#
# fetch-wasm-vm-distro.sh — download an unkernel distro image bundle (erofs) with curl.
#
# A distro is unkernel's bootable container userland (e.g. Alpine with apk),
# shipped as an erofs labelled `kwroot`. createKernel({ distro }) mounts it
# read-only under an overlay and runs its init. nano loads it via `wasm_vm.distro`.
#
# No node: the images are GitHub release assets, fetched with curl and checksum-
# verified against the release's distros.json. The release tag is the unkernel
# package version (so the kernel wasm and the distro match).
#
# Usage:
#   scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> <distro-name> <out.erofs>
#
#   <unkernel-package-dir>  unpacked unkernel npm package (for its version)
#   <distro-name>           e.g. alpine or debian
#   <out.erofs>             where to write the image
set -euo pipefail

if [[ $# -ne 3 ]]; then
  grep '^#' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi
PKG="$1"
NAME="$2"
OUT="$3"

command -v curl >/dev/null || { echo "error: curl not found" >&2; exit 1; }
[[ -f "$PKG/package.json" ]] || { echo "error: $PKG/package.json not found" >&2; exit 1; }

# Release tag = v<package version>; the kernel wasm and distro share it.
VER="$(sed -nE 's/.*"version"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p' "$PKG/package.json" | head -1)"
[[ -n "$VER" ]] || { echo "error: could not read version from $PKG/package.json" >&2; exit 1; }
BASE="https://github.com/pithings/unkernel/releases/download/v${VER}"
echo "unkernel v${VER}; distro '${NAME}' from ${BASE}" >&2

# Pull the index and read this distro's expected sha256 (best-effort: a block of
# a few lines follows the name entry in the pretty-printed JSON).
INDEX="$(curl -fsSL "${BASE}/distros.json")" || { echo "error: cannot fetch distros.json" >&2; exit 1; }
WANT_SHA="$(printf '%s\n' "$INDEX" | grep -A4 "\"${NAME}\"" | grep -oE '[0-9a-f]{64}' | head -1 || true)"
if ! printf '%s\n' "$INDEX" | grep -q "\"${NAME}\""; then
  echo "error: distro '${NAME}' not in index. Available:" >&2
  printf '%s\n' "$INDEX" | grep -oE '"name":[[:space:]]*"[a-z0-9]+"' | sed 's/.*"\([a-z0-9]*\)"$/  \1/' >&2
  exit 1
fi

echo "downloading ${NAME}.erofs ..." >&2
curl -fL --retry 3 "${BASE}/${NAME}.erofs" -o "$OUT"

# Verify the checksum if we have one and a sha256 tool.
if [[ -n "$WANT_SHA" ]]; then
  if command -v sha256sum >/dev/null 2>&1; then GOT="$(sha256sum "$OUT" | cut -d' ' -f1)";
  elif command -v shasum >/dev/null 2>&1; then GOT="$(shasum -a 256 "$OUT" | cut -d' ' -f1)";
  else GOT=""; echo "warning: no sha256 tool; skipping checksum" >&2; fi
  if [[ -n "$GOT" && "$GOT" != "$WANT_SHA" ]]; then
    echo "error: checksum mismatch for $OUT" >&2
    echo "  expected $WANT_SHA" >&2
    echo "  got      $GOT" >&2
    rm -f "$OUT"
    exit 1
  fi
  [[ -n "$GOT" ]] && echo "sha256 ok" >&2
else
  echo "warning: no expected sha256 found in index; skipping verification" >&2
fi

echo "wrote $OUT ($(wc -c < "$OUT") bytes) — distro '${NAME}' (unkernel v${VER})"
