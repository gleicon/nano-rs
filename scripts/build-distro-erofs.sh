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
#   - an image runtime, used only to pull the image and export its rootfs:
#       docker  the image is pulled for linux/arm64
#       sdme    Linux only, run as root; pulls for the host arch, so the host
#               must be arm64 (e.g. an aarch64 Lima VM on Apple Silicon)
#     DISTRO_RUNTIME=docker|sdme picks one; otherwise docker when present, else sdme.
#   - erofs-utils (mkfs.erofs):  macOS `brew install erofs-utils`,
#                                Debian/Ubuntu `apt install erofs-utils`
#
# A pid1 manager is injected as /sbin/init (overwriting the image's), so the
# image does not need its own init; see the injection step below. The image's
# OCI entrypoint/cmd is run by that init in the background, and a console shell is
# kept so `nano-rs worker console` and the manifest `command` drive the guest.
#
# Limits (by design — not full docker):
#   - The image MUST be aarch64/arm64 (unkernel is an aarch64 kernel).
#   - The image MUST have /bin/sh (true for ~all Docker Hub / GHCR base images).
#     A FROM-scratch / single-static-binary image has no shell and is unsupported
#     here (it would need a static pid1 binary baked in).
#   - Entrypoint/cmd are space-joined from the OCI config; this is not a general
#     shell quoter, so unusual quoting in a CMD may need a hand-written manifest
#     command instead. This boots the userland; it is not a full container runtime.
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
RUNTIME="${DISTRO_RUNTIME:-}"
if [[ -z "$RUNTIME" ]]; then
  if command -v docker >/dev/null; then RUNTIME=docker
  elif command -v sdme >/dev/null; then RUNTIME=sdme
  else echo "error: no image runtime found (docker or sdme)" >&2; exit 1
  fi
fi
case "$RUNTIME" in
  docker)
    command -v docker >/dev/null || { echo "error: docker not found" >&2; exit 1; }
    ;;
  sdme)
    command -v sdme >/dev/null || { echo "error: sdme not found" >&2; exit 1; }
    [[ $EUID -eq 0 ]] || { echo "error: the sdme runtime needs root; run with sudo" >&2; exit 1; }
    # sdme has no platform override: it pulls for the host arch.
    case "$(uname -m)" in
      aarch64|arm64) ;;
      *) echo "error: the sdme runtime needs an arm64 host (got $(uname -m)); unkernel is arm64" >&2; exit 1 ;;
    esac
    ;;
  *) echo "error: DISTRO_RUNTIME must be docker or sdme (got '$RUNTIME')" >&2; exit 1 ;;
esac
command -v mkfs.erofs >/dev/null || {
  echo "error: mkfs.erofs not found — install erofs-utils (brew install erofs-utils / apt install erofs-utils)" >&2
  exit 1
}

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
ROOT="$WORK/root"

if [[ "$RUNTIME" == docker ]]; then
  mkdir -p "$ROOT"
  echo "pulling $IMAGE (linux/arm64) ..." >&2
  docker pull --platform linux/arm64 "$IMAGE" >&2

  echo "exporting root file system ..." >&2
  CID="$(docker create --platform linux/arm64 "$IMAGE" /bin/sh)"
  trap 'docker rm -f "$CID" >/dev/null 2>&1 || true; rm -rf "$WORK"' EXIT
  docker export "$CID" | tar -x -C "$ROOT"
else
  # Import as a plain base rootfs. The guest's pid1 is the init injected below,
  # so skip sdme's systemd install and force past its missing-systemd refusal.
  # The rootfs is removed on exit; sdme's OCI blob cache keeps the layers.
  SDME_FS="kwdistro-$NAME-$$"
  # sdme needs the registry host in the reference; default to Docker Hub the
  # way docker does, so both runtimes take the same refs (e.g. alpine:3.20).
  SDME_REF="$IMAGE"
  FIRST="${IMAGE%%/*}"
  if [[ "$IMAGE" != */* || ( "$FIRST" != *.* && "$FIRST" != *:* && "$FIRST" != localhost ) ]]; then
    SDME_REF="docker.io/$IMAGE"
  fi
  echo "importing $SDME_REF with sdme ..." >&2
  sdme fs import "$SDME_REF" --name "$SDME_FS" --oci-mode base --install-packages no --force >&2
  trap 'sdme fs rm -f "$SDME_FS" >/dev/null 2>&1 || true; rm -rf "$WORK"' EXIT

  echo "exporting root file system ..." >&2
  sdme fs export "fs:$SDME_FS" "$ROOT" --fmt dir >&2
fi

# Inject a pid1 manager as /sbin/init, overwriting whatever the image ships, so
# the guest boots deterministically regardless of the image's own init. It sets
# up the basic mounts, runs the image's OCI entrypoint/cmd in the background, and
# execs a console shell on hvc0 so `nano-rs worker console` and the manifest
# `command` can drive the guest. Requires /bin/sh in the image (true for ~all
# Docker Hub / GHCR base images: alpine, debian, ubuntu, python, node, …); a
# FROM-scratch / single-static-binary image has no shell and is not supported by
# this script (it would need a static pid1 binary baked in instead).
# Accept a symlink too: /bin/sh is often an absolute symlink (e.g. -> /bin/busybox)
# whose target resolves inside the guest rootfs, not against the host root, so `-e`
# alone would wrongly reject it.
if [[ ! -e "$ROOT/bin/sh" && ! -L "$ROOT/bin/sh" ]]; then
  echo "error: image has no /bin/sh — cannot inject a shell init (scratch/static-only images unsupported)" >&2
  exit 1
fi

# Compose the image's command = Entrypoint + Cmd (OCI exec form) with proper
# shell quoting via jq's @sh, so e.g. ["nginx","-g","daemon off;"] runs intact.
# Fall back to a space-join when jq is absent (correct only for simple commands).
# sdme records both in the rootfs metadata, each already shell-quoted.
if [[ "$RUNTIME" == sdme ]]; then
  META="$(sdme config get | sed -n 's/^datadir = //p')/fs/.$SDME_FS.meta"
  EP="$(sed -n 's/^OCI_ENTRYPOINT=//p' "$META")"
  CMD="$(sed -n 's/^OCI_CMD=//p' "$META")"
  IMAGE_CMD="$EP${EP:+${CMD:+ }}$CMD"
elif command -v jq >/dev/null 2>&1; then
  IMAGE_CMD="$(docker inspect --format \
    '{{json .Config.Entrypoint}}{{"\n"}}{{json .Config.Cmd}}' "$IMAGE" 2>/dev/null \
    | jq -rs '((.[0] // []) + (.[1] // [])) | @sh')"
else
  IMAGE_CMD="$(docker inspect --format \
    '{{range .Config.Entrypoint}}{{.}} {{end}}{{range .Config.Cmd}}{{.}} {{end}}' "$IMAGE" 2>/dev/null \
    | sed 's/[[:space:]]*$//')"
  echo "warning: jq not found; image cmd space-joined (install jq for correct quoting)" >&2
fi

mkdir -p "$ROOT/sbin"
# Remove any existing /sbin/init first: it is often a symlink, and redirecting
# into it would follow the link (writing an absolute host path) and fail.
rm -f "$ROOT/sbin/init"
{
  echo '#!/bin/sh'
  echo '# wasm-vm pid1: minimal init for an unkernel guest built from an OCI image.'
  echo 'mount -t proc proc /proc 2>/dev/null'
  echo 'mount -t sysfs sysfs /sys 2>/dev/null'
  echo 'mount -t tmpfs tmpfs /tmp 2>/dev/null'
  echo 'mount -t tmpfs tmpfs /run 2>/dev/null'
  echo '# bring up loopback: vm.fetch reaches the guest server over 127.0.0.1,'
  echo '# and the base init that would do this is replaced by this pid1.'
  echo 'ip link set lo up 2>/dev/null || ifconfig lo up 2>/dev/null || true'
  echo '# unkernel distro contract: run the base rc and net setup (laid over the'
  echo '# image at boot) and keep kwbox tty serve running for exec/spawn/mounts.'
  echo '[ -x /usr/lib/kw/rc ] && /usr/lib/kw/rc'
  echo '[ -x /usr/lib/kw/net ] && /usr/lib/kw/net'
  echo '[ -x /usr/bin/kwbox ] && ( while :; do /usr/bin/kwbox tty serve; done ) &'
  if [[ -n "$IMAGE_CMD" ]]; then
    echo '# image entrypoint/cmd from the OCI config, run in the background:'
    echo "( $IMAGE_CMD ) &"
  fi
  echo '# console shell on hvc0 so the operator console and the manifest command'
  echo '# drive the guest; keeps pid1 alive (its exit would panic the kernel).'
  echo 'exec /bin/sh'
} > "$ROOT/sbin/init"
chmod 0755 "$ROOT/sbin/init"
echo "injected /sbin/init (pid1); image cmd: ${IMAGE_CMD:-<none>}" >&2

# The distro marker unkernel reads for its name / overlay identity.
mkdir -p "$ROOT/usr/lib"
printf '%s' "$NAME" > "$ROOT/usr/lib/kw-distro"

echo "building erofs (label kwroot) ..." >&2
rm -f "$OUT"
# --all-root: the exported tree keeps container uids; map everything to root so
# the image is self-consistent regardless of who runs mkfs.erofs.
# -b 4096: the erofs block size must be <= the guest page size (4096), or the
# unkernel kernel cannot mount it and silently falls back to the base shell.
# mkfs.erofs otherwise defaults to the host page size (16384 on arm64 macOS).
mkfs.erofs -b 4096 -L kwroot --all-root "$OUT" "$ROOT" >&2

echo "wrote $OUT ($(wc -c < "$OUT") bytes) — distro '$NAME' from $IMAGE"
