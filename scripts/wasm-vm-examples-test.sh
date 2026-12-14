#!/usr/bin/env bash
#
# wasm-vm-examples-test.sh — boot each examples/wasm-vm manifest against locally
# supplied unkernel artifacts and check it serves.
#
# Safe by construction: it never modifies the repo or your system. It writes only
# temporary manifests inside one private mktemp directory (removed on exit), starts
# the nano binary in the background, curls it, and stops that single process. No
# file is deleted outside that temp directory. The only network fetch is the
# alpine-url example, which downloads the distro named in its manifest (or
# --distro-url). A --distro-url pointing at unoci.dev boots a public OCI image
# straight from the internet (no local docker, no erofs on disk).
#
# Usage:
#   scripts/wasm-vm-examples-test.sh check [--art DIR ...]
#   scripts/wasm-vm-examples-test.sh run [NAME ...] [--art DIR ...] [options]
#
#   check              report which artifacts and example distros are present
#   run                run the named examples (default: every runnable one)
#   NAME               one or more of: egress alpine-url gitea wordpress nginx
#
# Options:
#   --art DIR          directory holding unkernel-up.wasm, the loader bundle, and
#                      the *.erofs distros. Repeatable; searched in order. May also
#                      be set via NANO_WASMVM_ART (colon-separated).
#   --nano PATH        nano binary (default: ./target/release/nano-rs, then the
#                      debug build, then nano-rs on PATH)
#   --kernel PATH      override the kernel wasm (default: unkernel-up.wasm in --art)
#   --bundle PATH      override the loader bundle (default: a *bundle*.js in --art)
#   --distro-url URL   distro URL for the alpine-url example (overrides its
#                      manifest). A unoci.dev URL boots a public OCI image from
#                      the internet, e.g.
#                      https://unoci.dev/v0/docker.io/library/alpine:3.20
#   --alpine-url URL   deprecated alias for --distro-url
#   --boot-scale N     multiply every example's boot wait by N (slow machines; N>=1)
#
# Exit status: 0 if every requested, runnable example passed; 1 if any failed;
# 2 on bad usage or missing prerequisites. A skipped example (distro absent) does
# not fail the run.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
EXDIR="$ROOT/examples/wasm-vm"

# --- the example table: NAME -> manifest, distro basename, host, port, path, boot
#     secs, and a grep -E pattern the served body must match to pass. A distro of
#     "URL" means the manifest's distro URL is used (see --distro-url).
ex_spec() {
  case "$1" in
    egress)     echo "egress.json|alpine.erofs|egress.local|8103|/|10|<(!doctype|html)" ;;
    alpine-url) echo "alpine-url.json|URL|alpine-url.local|8104|/|12|[0-9]+\.[0-9]+\.[0-9]+" ;;
    gitea)      echo "gitea.json|gitea.erofs|gitea.local|8101|/|18|[Gg]itea|[Ii]nstall" ;;
    wordpress)  echo "wordpress.json|wpsqlite.erofs|wp.local|8102|/wp-admin/install.php|20|[Ww]ordPress|wp-admin|installation" ;;
    nginx)      echo "nginx.json|nginx.erofs|nginx.local|8100|/|12|Welcome to nginx" ;;
    *) return 1 ;;
  esac
}
ALL_NAMES="egress alpine-url gitea wordpress nginx"

# --- argument parsing -------------------------------------------------------
CMD="${1:-}"; shift || true
[[ "$CMD" == "check" || "$CMD" == "run" ]] || { grep '^#' "$0" | sed 's/^# \{0,1\}//'; exit 2; }

declare -a ART_DIRS=()
NAMES=()
NANO_BIN=""; KERNEL_OVR=""; BUNDLE_OVR=""; ALPINE_URL=""; BOOT_SCALE=1
[[ -n "${NANO_WASMVM_ART:-}" ]] && IFS=':' read -r -a ART_DIRS <<< "$NANO_WASMVM_ART"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --art)        ART_DIRS+=("$2"); shift 2 ;;
    --nano)       NANO_BIN="$2"; shift 2 ;;
    --kernel)     KERNEL_OVR="$2"; shift 2 ;;
    --bundle)     BUNDLE_OVR="$2"; shift 2 ;;
    --distro-url) ALPINE_URL="$2"; shift 2 ;;
    --alpine-url) ALPINE_URL="$2"; shift 2 ;;   # deprecated alias
    --boot-scale) BOOT_SCALE="$2"; shift 2 ;;
    -h|--help)    grep '^#' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*)           echo "unknown option: $1" >&2; exit 2 ;;
    *)            NAMES+=("$1"); shift ;;
  esac
done
[[ "$BOOT_SCALE" =~ ^[1-9][0-9]*$ ]] || { echo "--boot-scale must be a positive integer" >&2; exit 2; }
[[ ${#NAMES[@]} -eq 0 ]] && read -r -a NAMES <<< "$ALL_NAMES"

# --- prerequisites ----------------------------------------------------------
command -v jq   >/dev/null || { echo "error: jq not found" >&2; exit 2; }
command -v curl >/dev/null || { echo "error: curl not found" >&2; exit 2; }

# Find a file by exact basename across the --art dirs; echo the first hit.
find_in_art() {
  local name="$1" d
  for d in "${ART_DIRS[@]}"; do
    [[ -f "$d/$name" ]] && { echo "$d/$name"; return 0; }
  done
  return 1
}
# Find the loader bundle: a conventional name, else any *bundle*.js in the dirs.
find_bundle() {
  local d f
  for d in "${ART_DIRS[@]}"; do
    for f in "$d"/unkernel.bundle.fetch.js "$d"/bundle-snap.js; do
      [[ -f "$f" ]] && { echo "$f"; return 0; }
    done
  done
  for d in "${ART_DIRS[@]}"; do
    f=$(ls -1 "$d"/*bundle*.js 2>/dev/null | head -1 || true)
    [[ -n "$f" ]] && { echo "$f"; return 0; }
  done
  return 1
}

resolve_kernel() { [[ -n "$KERNEL_OVR" ]] && { echo "$KERNEL_OVR"; return; }; find_in_art unkernel-up.wasm; }
resolve_bundle() { [[ -n "$BUNDLE_OVR" ]] && { echo "$BUNDLE_OVR"; return; }; find_bundle; }

resolve_nano() {
  [[ -n "$NANO_BIN" ]] && { echo "$NANO_BIN"; return; }
  for c in "$ROOT/target/release/nano-rs" "$ROOT/target/debug/nano-rs"; do
    [[ -x "$c" ]] && { echo "$c"; return; }
  done
  command -v nano-rs 2>/dev/null || true
}

# --- check ------------------------------------------------------------------
if [[ "$CMD" == "check" ]]; then
  [[ ${#ART_DIRS[@]} -gt 0 ]] || { echo "error: pass --art DIR (or set NANO_WASMVM_ART)" >&2; exit 2; }
  echo "artifact dirs: ${ART_DIRS[*]}"
  k=$(resolve_kernel || true); b=$(resolve_bundle || true); n=$(resolve_nano || true)
  printf '  %-8s %s\n' kernel "${k:-MISSING (unkernel-up.wasm)}"
  printf '  %-8s %s\n' bundle "${b:-MISSING (*bundle*.js)}"
  printf '  %-8s %s\n' nano   "${n:-MISSING (build it: cargo build --release)}"
  echo "examples:"
  for name in $ALL_NAMES; do
    IFS='|' read -r file distro host port path boot pat <<< "$(ex_spec "$name")"
    if [[ "$distro" == "URL" ]]; then
      printf '  %-10s runnable (distro: URL in %s)\n' "$name" "$file"
    elif p=$(find_in_art "$distro" 2>/dev/null); then
      printf '  %-10s runnable (distro: %s)\n' "$name" "$p"
    else
      printf '  %-10s SKIP (distro %s not in --art)\n' "$name" "$distro"
    fi
  done
  exit 0
fi

# --- run --------------------------------------------------------------------
[[ ${#ART_DIRS[@]} -gt 0 ]] || { echo "error: pass --art DIR (or set NANO_WASMVM_ART)" >&2; exit 2; }
NANO=$(resolve_nano || true);   [[ -n "$NANO" && -x "$NANO" ]] || { echo "error: nano binary not found (cargo build --release)" >&2; exit 2; }
KERNEL=$(resolve_kernel || true); [[ -n "$KERNEL" && -f "$KERNEL" ]] || { echo "error: kernel wasm not found in --art" >&2; exit 2; }
BUNDLE=$(resolve_bundle || true); [[ -n "$BUNDLE" && -f "$BUNDLE" ]] || { echo "error: loader bundle not found in --art" >&2; exit 2; }

TMPDIR_RUN="$(mktemp -d "${TMPDIR:-/tmp}/wasmvm-ex.XXXXXX")"
NANO_PID=""
cleanup() {
  [[ -n "$NANO_PID" ]] && { kill "$NANO_PID" 2>/dev/null || true; wait "$NANO_PID" 2>/dev/null || true; }
  rm -rf "$TMPDIR_RUN"
}
trap cleanup EXIT INT TERM

echo "nano:   $NANO"
echo "kernel: $KERNEL"
echo "bundle: $BUNDLE"
echo

pass=0; fail=0; skip=0
for name in "${NAMES[@]}"; do
  spec=$(ex_spec "$name") || { echo "[$name] unknown example; skipping" >&2; continue; }
  IFS='|' read -r file distro host port path boot pat <<< "$spec"
  manifest="$EXDIR/$file"
  [[ -f "$manifest" ]] || { echo "[$name] SKIP (no $manifest)"; skip=$((skip+1)); continue; }

  # Resolve the distro value: a URL, or a file found in --art.
  if [[ "$distro" == "URL" ]]; then
    if [[ -n "$ALPINE_URL" ]]; then
      distro_val="$ALPINE_URL"
    else
      distro_val="$(jq -r '.apps[0].wasm_vm.distro' "$manifest")"
      if [[ "$distro_val" == *REPLACE* ]]; then
        echo "[$name] SKIP (manifest distro URL has a REPLACE version; pass --distro-url URL)"
        skip=$((skip+1)); continue
      fi
    fi
  else
    if ! distro_val=$(find_in_art "$distro" 2>/dev/null); then
      echo "[$name] SKIP (distro $distro not in --art)"
      skip=$((skip+1)); continue
    fi
  fi

  # Rewrite the three REPLACE paths to the resolved artifacts, and drop any
  # snapshot_path (its REPLACE/ parent would not exist) so the run is self-contained.
  tmpcfg="$TMPDIR_RUN/$name.json"
  jq --arg k "$KERNEL" --arg b "$BUNDLE" --arg d "$distro_val" \
     '.apps[0].wasm_vm.kernel=$k | .apps[0].wasm_vm.bundle=$b | .apps[0].wasm_vm.distro=$d
      | del(.apps[0].wasm_vm.snapshot_path)' "$manifest" > "$tmpcfg"

  wait_s=$(( boot * BOOT_SCALE ))
  echo "[$name] booting ($file, distro=$(basename "$distro_val"), wait ${wait_s}s) ..."
  RUST_LOG=error "$NANO" run --config "$tmpcfg" >"$TMPDIR_RUN/$name.log" 2>&1 & NANO_PID=$!
  sleep "$wait_s"

  body="$(curl -s -m 60 -H "Host: $host" "http://127.0.0.1:$port$path" 2>/dev/null || true)"
  kill "$NANO_PID" 2>/dev/null || true; wait "$NANO_PID" 2>/dev/null || true; NANO_PID=""

  if printf '%s' "$body" | grep -qiE "$pat"; then
    line="$(printf '%s' "$body" | grep -iE "$pat" | head -1 | cut -c1-80)"
    echo "[$name] PASS — $line"
    pass=$((pass+1))
  else
    echo "[$name] FAIL — no match for /$pat/ (log: $TMPDIR_RUN/$name.log)"
    # Keep the failing log for inspection by copying it next to the repo's tmp.
    cp "$TMPDIR_RUN/$name.log" "${TMPDIR:-/tmp}/wasmvm-ex-$name.log" 2>/dev/null || true
    echo "        copied log to ${TMPDIR:-/tmp}/wasmvm-ex-$name.log"
    fail=$((fail+1))
  fi
done

echo
echo "summary: $pass passed, $fail failed, $skip skipped"
[[ $fail -eq 0 ]] && exit 0 || exit 1
