#!/usr/bin/env bash
#
# wasm-vm-doctor.sh — check the external tools the wasm-vm image pipeline needs.
#
# Report-only: it never installs or changes anything. For each dependency it
# prints status and, when missing, the exact install command for this platform.
# nano itself needs none of these at run time; they are build-time tools for
# producing the loader bundle and distro images.
#
# Usage:
#   scripts/wasm-vm-doctor.sh [unkernel-package-dir]
#
#   [unkernel-package-dir]  optional: also check it has dist/unkernel.wasm and
#                           dist/web.mjs (what build-wasm-vm-bundle.sh /
#                           fetch-wasm-vm-distro.sh consume).
#
# Exit status: 0 if every REQUIRED tool is present, 1 otherwise. "Required" means
# needed for at least one pipeline step; the report says which step each serves.
set -uo pipefail

# Pick the platform's package-install prefix for the hints.
if command -v brew >/dev/null 2>&1; then
  INSTALL="brew install"
elif command -v apt-get >/dev/null 2>&1; then
  INSTALL="sudo apt-get install -y"
elif command -v dnf >/dev/null 2>&1; then
  INSTALL="sudo dnf install -y"
else
  INSTALL="<your package manager> install"
fi

missing=0
ok()   { printf '  [ok]      %s\n' "$1"; }
bad()  { printf '  [MISSING] %s\n' "$1"; missing=$((missing+1)); }
note() { printf '            %s\n' "$1"; }

echo "wasm-vm dependency check"
echo

echo "Loader bundle (build-wasm-vm-bundle.sh):"
if command -v node >/dev/null 2>&1; then
  ok "node $(node --version 2>/dev/null)"
else
  bad "node — needed to run esbuild"
  note "install: $INSTALL node        (Debian/Ubuntu: nodejs npm)"
fi
if command -v npx >/dev/null 2>&1; then
  ok "npx (esbuild is fetched via npx at a pinned version on first build)"
else
  bad "npx — ships with Node; install Node"
fi

echo
echo "Distro image from an OCI image (build-distro-erofs.sh):"
if command -v docker >/dev/null 2>&1; then
  if docker info >/dev/null 2>&1; then
    ok "docker (daemon reachable)"
  else
    bad "docker present but its daemon is not reachable — start Docker"
  fi
else
  bad "docker — needed to export an image's root file system"
  note "install: $INSTALL docker       (or Docker Desktop on macOS)"
fi
if command -v mkfs.erofs >/dev/null 2>&1; then
  ok "mkfs.erofs ($(mkfs.erofs --version 2>&1 | head -1))"
else
  bad "mkfs.erofs — needed to build the erofs distro image"
  note "install: $INSTALL erofs-utils"
fi

echo
echo "Prebuilt distro download (fetch-wasm-vm-distro.sh):"
if command -v curl >/dev/null 2>&1; then
  ok "curl"
else
  bad "curl — needed to download a distro image"
  note "install: $INSTALL curl"
fi

echo
echo "Public OCI image from a URL (unoci — no local tools):"
ok "nothing — nano downloads the erofs at startup; no docker/erofs-utils needed"
note "set wasm_vm.distro to https://unoci.dev/v0/docker.io/library/<img>:<tag>"
note "(image must be public linux/arm64; see docs/wasm-vm.md)"

if [[ $# -ge 1 ]]; then
  echo
  echo "unkernel package ($1):"
  for f in dist/unkernel.wasm dist/web.mjs; do
    if [[ -f "$1/$f" ]]; then ok "$f"; else bad "$1/$f not found"; fi
  done
fi

echo
if [[ $missing -eq 0 ]]; then
  echo "All good: the wasm-vm image pipeline has what it needs."
  exit 0
fi
echo "$missing item(s) missing — install the ones for the steps you need. nano's"
echo "own build and run do not require any of these."
exit 1
