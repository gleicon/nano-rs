# wasm-vm example: run a Linux container

Boot a container rootfs (erofs distro) in a wasm-vm worker and serve it over HTTP.
Manifests here: `nginx.json` (static server), `gitea.json` (Go app + sqlite),
`wordpress.json` (php + sqlite; see `wordpress/`), `egress.json` (guest outbound
networking with a security-group policy), `alpine-url.json` (distro fetched from a
release URL — no local build).

![nginx container booting in a wasm-vm worker](../../website/media/wasm-vm-nginx.gif)

Verified on unkernel v0.3.0-261208 (`unkernel-up.wasm`):
- nginx:alpine (63 MB erofs, musl) — `curl` returns `<title>Welcome to nginx!</title>`, boot ~135 ms.
- gitea (190 MB erofs, Go + sqlite) — serves the install page, boot ~90 ms.
- WordPress (php-cli + sqlite drop-in, glibc Debian) — serves `/wp-admin/install.php`.
- debian.erofs (77 MB, glibc) — Debian 13 / glibc 2.41 boots.
- URL distro (`alpine-url.json`) — nano downloads `alpine.erofs` from the release URL at startup and boots it (`/etc/alpine-release` → `3.24.4`).

Reference: `docs/wasm-vm.md`. Tool prerequisites: `scripts/wasm-vm-doctor.sh`
(node, docker, erofs-utils, curl, jq). Images must be arm64 with a `/bin/sh`. Both
musl (alpine) and glibc (debian, php, …) boot: the distro init is injected, and
`build-distro-erofs.sh` injects a static busybox when the image lacks one, so the
image's own init (s6/systemd) is not required. The overlay root is read-only —
apps write to `/tmp` (or a tmpfs mounted over a path in the manifest `command`).

## Test them all (scripted)

`scripts/wasm-vm-examples-test.sh` boots each manifest against artifacts you point
it at and checks it serves. It is non-destructive: it writes only temp manifests in
a private mktemp dir (removed on exit), runs the nano binary in the background,
curls it, and stops that one process — it deletes nothing outside its temp dir.

```
# what's present (artifact dirs hold unkernel-up.wasm, the bundle, and *.erofs):
scripts/wasm-vm-examples-test.sh check --art /path/to/artifacts

# run all runnable examples (missing distros are skipped, not failed):
scripts/wasm-vm-examples-test.sh run --art /path/to/artifacts

# a subset, slow-machine boot waits:
scripts/wasm-vm-examples-test.sh run gitea wordpress --art DIR --boot-scale 2

# a public OCI image from the internet (unoci, no local distro):
scripts/wasm-vm-examples-test.sh run alpine-url --art DIR \
  --distro-url https://unoci.dev/v0/docker.io/library/alpine:3.20
```

`--art` is repeatable (artifacts may live in several dirs) and can be set via
`NANO_WASMVM_ART` (colon-separated). It auto-finds the nano binary under `target/`.
Each example prints PASS/FAIL against an expected response; a FAIL keeps its log.

## Steps

1. Build nano:

   ```
   cargo build --bin nano-rs
   ```

2. Get the kernel wasm and build the loader bundle. `<pkg>` is an unpacked
   `unkernel` npm package (`npm pack unkernel && tar -xzf unkernel-*.tgz` gives
   `package/`):

   ```
   scripts/build-wasm-vm-bundle.sh <pkg> ./out/unkernel.bundle.fetch.js
   ```

   The kernel wasm is a release asset. nano pumps one event loop per guest
   (uniprocessor), so use the `up` build:

   ```
   # download unkernel-up.wasm from the matching release, e.g.
   # https://github.com/pithings/unkernel/releases/download/v<ver>/unkernel-up.wasm
   ```

3. Get a distro. Prebuilt (curl, checksum-verified against the release's
   `distros.json`):

   ```
   scripts/fetch-wasm-vm-distro.sh <pkg> alpine ./out/alpine.erofs   # or: debian
   ```

   Or build one from any arm64 image (needs docker + erofs-utils):

   ```
   scripts/build-distro-erofs.sh nginx:alpine nginx ./out/nginx.erofs
   ```

   `wasm_vm.distro` also accepts an `http(s)://` URL — serve the erofs from static
   hosting or S3 and nano downloads it at startup (held in memory). Self-hosted;
   no third-party service required.

4. Edit `nginx.json`: replace the three `REPLACE/...` paths with the absolute
   paths to `unkernel-up.wasm`, `./out/unkernel.bundle.fetch.js`, and
   `./out/nginx.erofs`.

5. Run the daemon (boots the guest, logs the image boot time):

   ```
   ./target/debug/nano-rs run --config examples/wasm-vm/nginx.json
   # resident wasm-vm image ready in <N> ms (distro)
   ```

6. Reach nginx:

   ```
   curl -H 'Host: nginx.local' http://127.0.0.1:8100/
   # <title>Welcome to nginx!</title> ...
   ```

7. Attach the console in a separate terminal (optional):

   ```
   ./target/debug/nano-rs worker console nginx.local               # read-only
   ./target/debug/nano-rs worker console nginx.local --write --raw # interactive
   ./target/debug/nano-rs worker console nginx.local --worker 1     # pick a worker
   ```

   In `--write` mode Ctrl-C reaches the guest; detach with Ctrl-]. Run the
   daemon and the console in separate terminals.

## gitea (app + sqlite)

`gitea.json` boots the `gitea/gitea` image (Go binary + sqlite), 190 MB erofs.
Build the distro (`scripts/build-distro-erofs.sh gitea/gitea gitea ./out/gitea.erofs`),
set the three paths as above, then `curl -H 'Host: gitea.local' http://127.0.0.1:8101/`
reaches the install page.

Two gitea-specific points, handled in `gitea.json`'s `command`:

- gitea refuses to run as root (`mustNotRunAsRoot`); the injected init runs as
  root, so the command adds a `git` user and runs `su git -c 'gitea web …'`.
- gitea's `GITEA_CUSTOM` defaults to `/data`, which is on the read-only overlay;
  point it and the sqlite path at `/tmp` (writable tmpfs, ephemeral).

`gitea.json` sets `snapshot_path` (replace the `REPLACE/` path). The first run
cold-boots, warms the server with an internal probe, and writes a snapshot there
before serving client traffic; later runs restore from it and log
`ready in <N> ms (restored)`, skipping gitea's startup. Delete the file to force a
fresh capture (it is also auto-dropped on a kernel/distro change).

## distro from a URL (alpine-url.json)

`alpine-url.json` boots without building or fetching a distro to disk: `wasm_vm.distro`
is an `http(s)://` URL, and nano downloads the erofs once at startup (held in memory,
bounded 2 GiB, 5-minute timeout). Serve your own erofs from static hosting or S3 and
point many deployments at one URL; here it is the `alpine.erofs` release asset.

Replace the two `REPLACE/` paths (kernel wasm, loader bundle — still local) and the
`vREPLACE` in the URL with the unkernel release version (it must match the kernel
wasm's version). The version is the `version` field of the unkernel `package.json`,
e.g. `v0.3.0-261208-e33fa0c`. Then:

```
./target/debug/nano-rs run --config examples/wasm-vm/alpine-url.json
curl -H 'Host: alpine-url.local' http://127.0.0.1:8104/
# 3.24.4
# Linux unkernel ... aarch64 Linux
```

To boot a public OCI image straight from Docker Hub or GHCR with no local build,
point the URL at [unoci](https://unoci.dev) — it converts a public `linux/arm64`
image to a `kwroot` erofs server-side:

```
./target/debug/nano-rs run --config examples/wasm-vm/alpine-url.json   # distro set to:
# "distro": "https://unoci.dev/v0/docker.io/library/alpine:3.20"
```

The URL is trusted operator config (same tier as a local path); nano does not
allowlist hosts, so if app configs come from untrusted parties, allowlist distro
hosts upstream. The download is host-side — the wasm-vm isolate has no outbound.

## Notes

- `command` starts the image's workload (nginx's entrypoint here); `port` is the
  port it listens on.
- `console_enabled` works with any `limits.workers` count: each worker has its
  own console hub; `--worker N` selects one (default `0`). List workers and kind
  with `GET /admin/ps`.
- `idle_tick_ms` (server mode, ≥100) pumps the resident guest every N ms to keep
  it warm; unset/`0` keeps it frozen between requests. See `docs/wasm-vm.md`.
- Any arm64 image works: build or fetch the distro, set `command` to its server
  start-up, set `port` to its listen port. Writes outside `/tmp` hit the read-only
  overlay — point data/config dirs at `/tmp` (ephemeral).
- **Egress is deny-all** until `wasm_vm.network` opens it (security-group model).
  `egress.json` shows a guest fetching out with a **hostname** rule
  (`to: "example.com"`, admitting the IPs it resolves to) plus a UDP DNS rule;
  without a `network` block the same `wget` fails (`bad address`). Rules take a CIDR
  or a hostname, `proto: tcp|udp`. See the Networking section of `docs/wasm-vm.md`.
