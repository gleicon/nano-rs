# wasm-vm example: run the nginx container

Boot a distro built from the `nginx:alpine` Docker image in a wasm-vm worker and
serve its default page over HTTP. `nginx.json` in this directory is the manifest.

Verified: `curl` returns `<title>Welcome to nginx!</title>` (HTTP 200).

Reference: `docs/wasm-vm.md`. Tool prerequisites: `scripts/wasm-vm-doctor.sh`
(node, docker, erofs-utils, curl, jq). Supported images are arm64 and
busybox/alpine-based (alpine, nginx:alpine, python:alpine, node:alpine, …).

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
   # kernel wasm is at <pkg>/dist/unkernel.wasm
   ```

3. Build a distro from the nginx image (needs docker + erofs-utils):

   ```
   scripts/build-distro-erofs.sh nginx:alpine nginx ./out/nginx.erofs
   ```

4. Edit `nginx.json`: replace the three `REPLACE/...` paths with the absolute
   paths to `unkernel.wasm`, `./out/unkernel.bundle.fetch.js`, and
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

## Notes

- `command` starts the image's workload (nginx's entrypoint here); `port` is the
  port it listens on.
- `console_enabled` works with any `limits.workers` count: each worker has its
  own console hub; `--worker N` selects one (default `0`). List workers and kind
  with `GET /admin/ps`.
- `idle_tick_ms` (server mode, ≥100) pumps the resident guest every N ms to keep
  it warm; unset/`0` keeps it frozen between requests. See `docs/wasm-vm.md`.
- Other arm64 busybox/alpine images work the same way: build the distro from the
  image, set `command` to its server start-up, and set `port` to its listen port.
