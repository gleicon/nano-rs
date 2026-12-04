#!/usr/bin/env bash
#
# build-distro-erofs.sh — turn a container image into an unkernel distro bundle.
#
# unkernel's `createKernel({ distro })` boots any erofs/ext4 file system that is
# shaped like a distro (README "Add disks"): labelled `kwroot`, an aarch64 user
# space with a working `/bin/sh` and an executable `/sbin/init` (or
# `/usr/local/sbin/kw-init`), plus `/usr/lib/kw-distro` naming it. This script
# takes an OCI/container image, exports its root file system, adds that glue, and
# writes the erofs — the "proper image bundle" a nano wasm-vm's `wasm_vm.distro` points at.
#
# No node and no nano are involved: this is offline image tooling. nano itself
# boots the result with no node at run time.
#
# Usage:
#   scripts/build-distro-erofs.sh <image-ref> <distro-name> <out.erofs>
#
#   <image-ref>     an OCI image, e.g. alpine:3.20 or ghcr.io/you/app:tag
#   <distro-name>   the /usr/lib/kw-distro name, [a-z0-9]+, e.g. alpine
#   <out.erofs>     output image path
#
# Requirements:
#   - docker (used only to export the rootfs; the image is pulled for linux/arm64)
#   - erofs-utils (mkfs.erofs):  macOS `brew install erofs-utils`,
#                                Debian/Ubuntu `apt install erofs-utils`
#
# Limits (by design — not full docker):
#   - The image MUST be aarch64/arm64 (unkernel is an aarch64 kernel).
#   - The image MUST have a working /sbin/init that reaches a shell on the console
#     (busybox/alpine, debian, ubuntu do). A `FROM scratch` single-binary image
#     has no shell/init and will not boot to a console this way.
#   - The container's own CMD/ENTRYPOINT is not run as init; a tab's `command`
#     (injected over the console) starts the workload. This boots the userland;
#     it is not a container-runtime.
set -euo pipefail

if [[ $# -ne 3 ]]; then
  grep '^#' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi
IMAGE="$1"
NAME="$2"
OUT="$3"

if ! [[ "$NAME" =~ ^[a-z0-9]+$ ]]; then
  echo "error: distro-name must match [a-z0-9]+ (got '$NAME')" >&2
  exit 1
fi
command -v docker >/dev/null || { echo "error: docker not found" >&2; exit 1; }
command -v mkfs.erofs >/dev/null || {
  echo "error: mkfs.erofs not found — install erofs-utils (brew install erofs-utils / apt install erofs-utils)" >&2
  exit 1
}

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
ROOT="$WORK/root"
mkdir -p "$ROOT"

echo "pulling $IMAGE (linux/arm64) ..." >&2
docker pull --platform linux/arm64 "$IMAGE" >&2

echo "exporting root file system ..." >&2
CID="$(docker create --platform linux/arm64 "$IMAGE" /bin/sh)"
trap 'docker rm -f "$CID" >/dev/null 2>&1 || true; rm -rf "$WORK"' EXIT
docker export "$CID" | tar -x -C "$ROOT"

# Ensure an init unkernel can run. Most base images ship /sbin/init; fall back to
# busybox or sh so the guest reaches a console.
if [[ ! -e "$ROOT/sbin/init" ]]; then
  mkdir -p "$ROOT/sbin"
  if [[ -e "$ROOT/bin/busybox" ]]; then
    ln -sf /bin/busybox "$ROOT/sbin/init"
  elif [[ -e "$ROOT/bin/sh" ]]; then
    ln -sf /bin/sh "$ROOT/sbin/init"
  else
    echo "error: image has no /sbin/init, /bin/busybox or /bin/sh — cannot boot to a console" >&2
    exit 1
  fi
  echo "added /sbin/init -> $(readlink "$ROOT/sbin/init")" >&2
fi

# The distro marker unkernel reads for its name / overlay identity.
mkdir -p "$ROOT/usr/lib"
printf '%s' "$NAME" > "$ROOT/usr/lib/kw-distro"

echo "building erofs (label kwroot) ..." >&2
rm -f "$OUT"
# --all-root: the exported tree keeps container uids; map everything to root so
# the image is self-consistent regardless of who runs mkfs.erofs.
mkfs.erofs -L kwroot --all-root "$OUT" "$ROOT" >&2

echo "wrote $OUT ($(wc -c < "$OUT") bytes) — distro '$NAME' from $IMAGE"
