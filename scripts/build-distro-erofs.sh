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
command -v docker >/dev/null || { echo "error: docker not found" >&2; exit 1; }
command -v mkfs.erofs >/dev/null || {
  echo "error: mkfs.erofs not found — install erofs-utils (brew install erofs-utils / apt install erofs-utils)" >&2
  exit 1
}

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
ROOT="$WORK/root"
mkdir -p "$ROOT"

# Pull a registry image; tolerate failure so a locally-built image (not on any
# registry) is used as-is instead of aborting.
echo "pulling $IMAGE (linux/arm64) ..." >&2
docker pull --platform linux/arm64 "$IMAGE" >&2 || echo "pull failed; using local image $IMAGE if present" >&2

echo "exporting root file system ..." >&2
CID="$(docker create --platform linux/arm64 "$IMAGE" /bin/sh)"
trap 'docker rm -f "$CID" >/dev/null 2>&1 || true; rm -rf "$WORK"' EXIT
docker export "$CID" | tar -x -C "$ROOT"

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
# Best-effort only (it is logged, not baked in — the manifest `command` runs the
# workload), so a `docker image inspect` that fails must not abort the build:
# `|| true` keeps the subshell successful under `set -e`.
if command -v jq >/dev/null 2>&1; then
  IMAGE_CMD="$( (docker image inspect --format \
    '{{json .Config.Entrypoint}}{{"\n"}}{{json .Config.Cmd}}' "$IMAGE" 2>/dev/null \
    | jq -rs '((.[0] // []) + (.[1] // [])) | @sh') || true )"
else
  IMAGE_CMD="$( (docker image inspect --format \
    '{{range .Config.Entrypoint}}{{.}} {{end}}{{range .Config.Cmd}}{{.}} {{end}}' "$IMAGE" 2>/dev/null \
    | sed 's/[[:space:]]*$//') || true )"
  echo "warning: jq not found; image cmd space-joined (install jq for correct quoting)" >&2
fi

# unkernel mounts the distro read-only under an overlay and runs the DISTRO's
# /sbin/init. The guest agent kwbox and the kw tools (/usr/bin/kwbox,
# /usr/lib/kw, /kw) live in the base layer and show through the overlay; they set
# up networking and the vsock bridge that vm.fetch needs — but only if the
# distro's /sbin/init is busybox-init reading an /etc/inittab that starts
# `kwbox tty serve`. So point /sbin/init at busybox and install the kw inittab.
# Alpine ships busybox; glibc images (debian, ubuntu, the official php/wordpress
# images, …) do not, so inject a static one from the busybox image rather than
# rejecting them — any arm64 image with /bin/sh then boots.
mkdir -p "$ROOT/bin"
if [[ ! -e "$ROOT/bin/busybox" && ! -L "$ROOT/bin/busybox" ]]; then
  echo "image has no /bin/busybox; injecting a static busybox from busybox:musl ..." >&2
  docker pull --platform linux/arm64 busybox:musl >&2
  BB_CID="$(docker create --platform linux/arm64 busybox:musl)"
  docker cp "$BB_CID:/bin/busybox" "$ROOT/bin/busybox" >&2
  docker rm -f "$BB_CID" >/dev/null 2>&1 || true
  [[ -s "$ROOT/bin/busybox" ]] || { echo "error: failed to inject busybox" >&2; exit 1; }
  chmod 0755 "$ROOT/bin/busybox"
fi
mkdir -p "$ROOT/sbin"
rm -f "$ROOT/sbin/init" "$ROOT/init"
ln -sf /bin/busybox "$ROOT/sbin/init"
mkdir -p "$ROOT/etc"
cat > "$ROOT/etc/inittab" <<'INITTAB'
::sysinit:/usr/lib/kw/rc
::sysinit:/usr/lib/kw/welcome
::sysinit:/usr/lib/kw/net
hvc0::respawn:/usr/bin/kwbox tty login
::respawn:/usr/bin/kwbox tty serve
::ctrlaltdel:/sbin/reboot
::shutdown:/usr/lib/kw/shutdown
INITTAB
echo "set /sbin/init -> busybox + kw inittab; image cmd (start via manifest command): ${IMAGE_CMD:-<none>}" >&2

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
# -zlz4hc: compress; nano injects the whole image into guest memory, so a smaller
# image is a smaller resident footprint (a 676 MB php+wordpress tree -> ~326 MB).
# unkernel reads lz4-compressed erofs.
mkfs.erofs -zlz4hc -b 4096 -L kwroot --all-root "$OUT" "$ROOT" >&2

echo "wrote $OUT ($(wc -c < "$OUT") bytes) — distro '$NAME' from $IMAGE"
