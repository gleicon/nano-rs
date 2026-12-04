# wasm-vm container example (Alpine)

Boot an Alpine Linux guest in a wasm-vm worker and serve HTTP from inside it,
with an operator console. `alpine.json` in this directory is the manifest.

Reference: `docs/wasm-vm.md`. Tool prerequisites: `scripts/wasm-vm-doctor.sh`.

## Steps

1. Build the binary with the feature:

   ```
   cargo build --features wasm-vm --bin nano-rs
   ```

2. Produce the kernel, loader bundle, and distro image into `./out`. `<pkg>` is
   an unpacked `unkernel` npm package (`npm pack unkernel && tar -xzf unkernel-*.tgz`
   gives `package/`):

   ```
   scripts/wasm-vm-setup.sh <pkg> alpine ./out
   ```

   It prints the three absolute paths (kernel, bundle, distro).

   To build the distro from an arm64 OCI image instead of fetching Alpine:

   ```
   scripts/build-distro-erofs.sh alpine:3.20 alpinedocker ./out/app.erofs
   ```

3. Edit `alpine.json`: replace the three `REPLACE/...` paths with the paths from
   step 2 (absolute).

4. Run the daemon:

   ```
   ./target/debug/nano-rs run --config examples/wasm-vm/alpine.json
   ```

   It boots the guest and logs the image boot time:
   `resident wasm-vm image ready in <N> ms (distro)`.

5. Reach the guest's HTTP server:

   ```
   curl -H 'Host: app.local' http://127.0.0.1:8100/
   # -> hello-from-alpine-container
   ```

6. Attach the console in a separate terminal:

   ```
   ./target/debug/nano-rs worker console app.local               # read-only
   ./target/debug/nano-rs worker console app.local --write --raw # interactive
   ```

   In `--write` mode Ctrl-C reaches the guest; detach with Ctrl-]. Run the
   daemon and the console in separate terminals.

## Notes

- `/` in the guest is a read-only overlay; write to `/tmp`.
- `console_enabled` requires `limits.workers = 1`.
- The manifest `command` starts the workload (busybox `nc` HTTP responder here),
  not the image's CMD.
