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

- `WasmVmPool::dispatch` round-robins with `try_send` on a per-worker
  `sync_channel` (depth 8). A full queue returns `Err` without trying another
  worker; under uneven load a request can be rejected while a different worker is
  idle. Candidate change: probe other workers before failing.
- The console control task is a detached `tokio::spawn` (accept loop), not joined
  on shutdown. It holds `Arc<ConsoleHub>` after pool shutdown until process exit.

## Test coverage gaps

- `tests/wasm_vm_live.rs` is opt-in (env `NANO_WASM_VM_KERNEL`/
  `NANO_WASM_VM_BUNDLE`/`NANO_WASM_VM_DISTRO`); it needs the ~12 MB kernel wasm
  and a bundle, so CI without those skips it.
- No automated test for the raw-TTY attach path (`RawTty::enable` returns `None`
  off a TTY, so it is not exercisable without a pty).
- `build-distro-erofs.sh` is verified only for arm64 images with a console shell
  (alpine). Other base images are untested.

## Open items (need a decision)

- `build-distro-erofs.sh` requires an image with `/sbin/init` reaching a console
  shell. Arbitrary OCI images (no shell/init, non-arm64) are unsupported; closing
  that gap requires an init shim and is not designed.
- Example cleanup: `jspi_probe`, `unkernel_boot`, `wasm_vm_fetch_probe` removed
  (superseded by `tests/wasm_vm_live.rs`); `wasm_vm_pool_serve` and
  `wasm_vm_manifest_serve` kept as API usage examples.
