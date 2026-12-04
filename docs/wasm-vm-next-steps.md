# wasm-vm worker: status and next steps

Status of the `wasm-vm` worker: what exists, what is out of scope, and open
items.

## Implemented

- Exec and resident `server` modes; per-worker resident guest reused across
  requests via `vm.fetch` over vsock.
- Lifetime bounds (idle / max-age / max-requests) with a timed-receive reaper;
  eager or lazy boot. Total image boot time logged at ready.
- Binary-safe request/response (ArrayBuffer in, Uint8Array out); multi-value
  headers incl. `Set-Cookie` via `getSetCookie()`.
- Operator console over a `0600` Unix control socket (peer-uid authorized):
  read-only, or `--write` with raw-TTY interactive mode (detach `Ctrl-]`).
- Distro images: `createKernel({ distro })` with a bytes-backed read-only
  `BlockDevice`; build from an OCI image (`build-distro-erofs.sh`) or fetch a
  prebuilt one (`fetch-wasm-vm-distro.sh`).
- Config validation: `wasm_vm.console_enabled` requires `limits.workers = 1`.
- Tooling: `wasm-vm-doctor.sh`, `wasm-vm-setup.sh`, `build-wasm-vm-bundle.sh`.

## Out of scope (design, not pending work)

- Streaming request/response bodies and trailers. Mainline nano buffers bodies
  end to end (`NanoRequest`/`NanoResponse` hold `Option<Bytes>`; the axum front
  reads the whole body). A wasm-vm would be re-buffered at that boundary.
- Container-runtime semantics: no OCI CMD/entrypoint execution, no image layers
  at run time, no orchestration. The manifest `command` starts the workload.
- Per-guest console with `workers > 1`: the hub fans in/out per pool. Rejected by
  validation rather than multiplexed.

## Concurrency notes

Reviewed; no correctness fix outstanding. The isolate is `!Send` and stays on
its worker thread; V8 platform init is a `std::sync::Once`; `ConsoleHub` uses
short Mutex locks (none across await) plus `Relaxed` atomics.

- `WasmVmPool::dispatch` probes all workers from a round-robin start and rejects
  only when every per-worker `sync_channel` (depth 8) is full or disconnected, so
  a busy worker no longer rejects while another is idle.
- The console control task selects accept against a shutdown-flag poll, so it
  stops with the daemon and removes the control socket on shutdown.

## Test coverage gaps

- `tests/wasm_vm_live.rs` is opt-in (env `NANO_WASM_VM_KERNEL`/
  `NANO_WASM_VM_BUNDLE`/`NANO_WASM_VM_DISTRO`); it needs the ~12 MB kernel wasm
  and a bundle, so CI without those skips it.
- `build-distro-erofs.sh` is verified only for arm64 images with a console shell
  (alpine). Other base images are untested.

## Open items

- `build-distro-erofs.sh` injects a pid1 (`/sbin/init`) that runs the image's OCI
  entrypoint/cmd and keeps a console shell, so any arm64 image with `/bin/sh`
  boots (verified from `alpine:3.20`). Still unsupported: FROM-scratch /
  single-static-binary images (no shell) — they would need a static pid1 binary
  baked in; and complex CMD quoting (tokens are space-joined, not shell-quoted).
- Example cleanup: `jspi_probe`, `unkernel_boot`, `wasm_vm_fetch_probe` removed
  (superseded by `tests/wasm_vm_live.rs`); `wasm_vm_pool_serve` and
  `wasm_vm_manifest_serve` kept as API usage examples.
