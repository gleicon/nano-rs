#!/usr/bin/env bash
#
# smoke.sh — one-command manual tests of nano-rs. Boots a worker, curls it,
# asserts the response, and cleans up. Keeps the Makefile thin: `make smoke`
# and `make smoke-wasmvm` are one-line wrappers around this.
#
# Usage:
#   scripts/smoke.sh js              boot the JS worker (zero external inputs)
#   scripts/smoke.sh wasmvm          boot the wasm-vm worker (nginx via unoci)
#   scripts/smoke.sh vm              boot a wasm-vm guest and keep it up so you
#                                    can attach a console from another terminal
#
# The wasm-vm test needs two build artifacts that nano does not ship: the
# unkernel kernel wasm and the loader bundle. This script provisions them
# automatically into a cache dir (downloads ~12 MB kernel from the unkernel
# GitHub release + builds the bundle from the unkernel npm package, both pinned
# to the same version), then reuses them on later runs. Override the location or
# supply your own with NANO_KERNEL / NANO_BUNDLE.
#
# Env:
#   NANO_KERNEL   path to a kernel wasm (skips kernel download)
#   NANO_BUNDLE   path to a loader bundle (skips bundle build)
#   NANO_DISTRO   wasm-vm distro (default: nginx via unoci)
#   NANO_ART_DIR  provisioning cache (default: $HOME/.cache/nano-rs/wasm-vm)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/nano-rs"
ART_DIR="${NANO_ART_DIR:-$HOME/.cache/nano-rs/wasm-vm}"
UNKERNEL_REPO="pithings/unkernel"

log()  { printf '%s\n' "$*" >&2; }
die()  { log "error: $*"; exit 1; }

ensure_bin() {
  [ -x "$BIN" ] && return
  log "building nano-rs (release)..."
  ( cd "$ROOT" && cargo build --release --bin nano-rs >&2 )
}

# Boot nano on a config, wait until it answers, assert the body, always kill it.
#   boot_assert <config> <curl-args...> -- <needle>
boot_assert() {
  local cfg="$1"; shift
  local needle="${!#}"           # last arg
  set -- "${@:1:$(($#-2))}"      # drop trailing "--" <needle>
  local log_file; log_file="$(mktemp)"
  "$BIN" run -c "$cfg" >"$log_file" 2>&1 &
  local pid=$! rc=0 out="" i
  for ((i=0; i<120; i++)); do
    out="$(curl -sf "$@" 2>/dev/null)" && [ -n "$out" ] && break
    if ! kill -0 "$pid" 2>/dev/null; then
      log "nano exited early; log:"; cat "$log_file" >&2; return 1
    fi
    sleep 1
  done
  log "response: $out"
  case "$out" in
    *"$needle"*) rc=0 ;;
    *) log "FAIL: response did not contain '$needle'. log:"; cat "$log_file" >&2; rc=1 ;;
  esac
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  return $rc
}

provision_wasmvm() {
  # Honor caller-supplied artifacts verbatim.
  if [ -n "${NANO_KERNEL:-}" ] || [ -n "${NANO_BUNDLE:-}" ]; then
    [ -f "${NANO_KERNEL:-}" ] || die "NANO_KERNEL is set but not a file: ${NANO_KERNEL:-}"
    [ -f "${NANO_BUNDLE:-}" ] || die "NANO_BUNDLE is set but not a file: ${NANO_BUNDLE:-}"
    return
  fi
  NANO_KERNEL="$ART_DIR/unkernel-up.wasm"
  NANO_BUNDLE="$ART_DIR/unkernel.bundle.fetch.js"
  if [ -f "$NANO_KERNEL" ] && [ -f "$NANO_BUNDLE" ]; then
    log "using cached artifacts in $ART_DIR"
    return
  fi
  command -v node >/dev/null 2>&1 || die "node not found — needed to build the loader bundle (brew install node)"
  command -v npm  >/dev/null 2>&1 || die "npm not found — needed to fetch the unkernel package"
  mkdir -p "$ART_DIR"
  local ver tag tmp
  ver="$(npm view unkernel version)"
  tag="v$ver"
  log "provisioning unkernel $tag into $ART_DIR (one-time)..."

  # Bundle: flatten the npm package's loader with the repo's pinned recipe.
  if [ ! -f "$NANO_BUNDLE" ]; then
    tmp="$(mktemp -d)"
    ( cd "$tmp" && npm pack "unkernel@$ver" >/dev/null && tar -xzf unkernel-*.tgz )
    "$ROOT/scripts/build-wasm-vm-bundle.sh" "$tmp/package" "$NANO_BUNDLE" >&2
    rm -rf "$tmp"
  fi

  # Kernel: the uniprocessor build, version-matched to the bundle.
  if [ ! -f "$NANO_KERNEL" ]; then
    if command -v gh >/dev/null 2>&1; then
      env -u GITHUB_TOKEN -u GH_TOKEN gh release download "$tag" -R "$UNKERNEL_REPO" \
        -p unkernel-up.wasm -D "$ART_DIR" --clobber >&2
    else
      curl -fL -o "$NANO_KERNEL" \
        "https://github.com/$UNKERNEL_REPO/releases/download/$tag/unkernel-up.wasm"
    fi
  fi
  [ -f "$NANO_KERNEL" ] && [ -f "$NANO_BUNDLE" ] || die "provisioning did not produce both artifacts"
}

smoke_js() {
  ensure_bin
  log "booting JS worker (examples/configs/kv-counter.json)..."
  boot_assert "$ROOT/examples/configs/kv-counter.json" \
    http://localhost:8080/ -- '"hits":'
  log "SMOKE PASS"
}

smoke_wasmvm() {
  ensure_bin
  provision_wasmvm
  local distro cfg
  distro="${NANO_DISTRO:-https://unoci.dev/v0/docker.io/library/nginx:alpine}"
  cfg="$(mktemp).json"
  sed -e "s|\"kernel\": \".*\"|\"kernel\": \"$NANO_KERNEL\"|" \
      -e "s|\"bundle\": \".*\"|\"bundle\": \"$NANO_BUNDLE\"|" \
      -e "s|\"distro\": \".*\"|\"distro\": \"$distro\"|" \
      "$ROOT/examples/wasm-vm/nginx.json" > "$cfg"
  log "booting wasm-vm worker (nginx, distro=$distro)..."
  boot_assert "$cfg" -H 'Host: nginx.local' http://127.0.0.1:8100/ -- 'Welcome to nginx'
  log "SMOKE-WASMVM PASS"
}

# Boot a wasm-vm guest in the foreground and keep it resident so an operator
# console can attach from a second terminal. Does not assert; Ctrl-C to stop.
run_vm() {
  ensure_bin
  provision_wasmvm
  local distro cfg host
  distro="${NANO_DISTRO:-https://unoci.dev/v0/docker.io/library/nginx:alpine}"
  host="nginx.local"
  cfg="$(mktemp).json"
  sed -e "s|\"kernel\": \".*\"|\"kernel\": \"$NANO_KERNEL\"|" \
      -e "s|\"bundle\": \".*\"|\"bundle\": \"$NANO_BUNDLE\"|" \
      -e "s|\"distro\": \".*\"|\"distro\": \"$distro\"|" \
      "$ROOT/examples/wasm-vm/nginx.json" > "$cfg"
  log ""
  log "Booting guest '$host' (distro=$distro). Leave this terminal running."
  log "In a SECOND terminal, attach the console:"
  log "    $BIN worker console $host --write --raw"
  log "  (read-only, no keystrokes:  $BIN worker console $host)"
  log "  Detach with Ctrl-] ; HTTP check:  curl -H 'Host: $host' http://127.0.0.1:8100/"
  log ""
  exec "$BIN" run -c "$cfg"
}

case "${1:-}" in
  js)     smoke_js ;;
  wasmvm) smoke_wasmvm ;;
  vm)     run_vm ;;
  *) log "usage: $0 {js|wasmvm|vm}"; exit 2 ;;
esac
