# wasm-vm architecture

The `wasm-vm` worker runs an unkernel (Linux compiled to WebAssembly) guest
inside a V8 isolate and serves it over HTTP. It is a worker profile alongside the
JavaScript worker, part of the default `nano` build. Operator guide:
`docs/wasm-vm.md`.

## Layers

```
HTTP request
  -> WasmVmPool (one worker thread per worker)
       -> V8 isolate (heap-capped, !Send, pinned to the thread)
            -> unkernel loader bundle (defines globalThis.createKernel)
                 -> vm = createKernel({ kernel, distro })   (unkernel SDK)
                      -> Linux-in-WASM guest + its HTTP server
```

nano drives unkernel's JavaScript SDK from Rust through V8; it does not implement
virtio or vsock itself. The guest's devices (block, net, the vsock the SDK's
`vm.fetch` reaches) are unkernel's in-WASM implementations bridged to the SDK.

## Components

- **`WasmVmPool`** (`src/worker/wasm_vm/pool.rs`) — a worker pool, parallel to the
  JS `WorkerPool`, with its own worker threads. Routing dispatches to it uniformly
  (`HandlerType::WasmVm`). Dispatch probes all workers before rejecting.
- **The isolate + boot driver** (`mod.rs`, `resident.rs`) — a heap-capped V8
  isolate per guest. The isolate is `!Send` and lives on its worker thread for the
  guest's life. nano installs the host globals the SDK expects, loads the bundle,
  injects the kernel wasm (and distro erofs) as `ArrayBuffer`s, and runs the boot
  script. V8 has no event loop, so nano drives one (timers + `pump_message_loop` +
  microtask checkpoint) until the SDK's async calls resolve.
- **Host shim** (`shim.rs`) — the globals unkernel needs that nano does not bind
  by default: `queueMicrotask`, `navigator`, `MessageChannel`, `performance`, and
  the `createKernel` option builder (`__kernelOpts`) that wraps the injected distro
  bytes in a read-only in-memory `BlockDevice`.
- **Operator console** (`console.rs`) — a `0600` Unix control socket, peer-uid
  authorized, that bridges the guest serial console (`vm.onOutput`/`vm.write`) to a
  local client. Read-only by default; interactive raw-TTY under `--write`.

## Execution modes

- **exec** — each request boots a guest, runs a command, returns its output.
- **server** — one guest stays resident per worker; each request is one
  `vm.fetch(url, init)` into the guest's HTTP server over vsock. Lifetime bounds
  (idle / age / request count) recycle the guest; a reaper enforces them without
  traffic.

Request body is injected as an `ArrayBuffer`; the response body is read back from
a `Uint8Array` (no base64). Headers cross as `[name, value]` pairs, preserving
duplicates (including `Set-Cookie` via `getSetCookie()`); hop-by-hop and framing
headers from the untrusted guest are dropped.

## Container model

A distro is a container rootfs mounted read-only. unkernel mounts it under an
overlay and runs the distro's `/sbin/init`; the kw guest agent (`kwbox`,
`/usr/lib/kw`) lives in unkernel's base layer and shows through the overlay. A
bootable distro therefore needs `/sbin/init` -> busybox and the kw `/etc/inittab`
(which starts `kwbox tty serve` and networking). `scripts/build-distro-erofs.sh`
adds this to an arm64 busybox/alpine OCI image and writes a `kwroot` erofs
(block size 4096 — the erofs block size must be <= the guest page size).

## Design decisions

- **Buffered, not streamed.** Request and response bodies are buffered end to end,
  matching nano's HTTP model; there is no streaming or trailers. A whole-body
  `vm.fetch` over vsock is the correct shape.
- **Per-worker console.** Each worker owns a console hub; an operator attaches to
  one worker at a time (`--worker N`), so `console_enabled` works with any
  `workers` count.
- **Frozen between requests, optional idle tick.** A resident guest advances only
  while nano pumps it, and nano pumps only while serving a request (or while a
  console is attached). An opt-in `idle_tick_ms` pumps a bounded burst each tick to
  keep a guest's runnable work advancing while idle; at the bound it is a
  "keep warm", not a cron scheduler (guest timer/`sleep` jobs need more contiguous
  pump than the CPU cap allows).
- **Part of default nano.** Built unconditionally; the console is Unix-only.
- **Not a container runtime.** It boots a userland and serves HTTP; no image
  layers at run time, no orchestration.

## Security model

The guest is untrusted.

- **Heap:** a near-heap-limit callback terminates the guest instead of letting V8
  abort the process on OOM; a tripped guest is recycled. The response body copied
  to the host is capped.
- **Execution:** a watchdog (the shared `CpuTimeoutGuard`) terminates a guest that
  overruns its budget, including one wedged inside a pump where the event-loop
  deadline is not checked.
- **Response framing:** guest-controlled hop-by-hop/framing headers are stripped so
  the guest cannot desync the proxied response; error bodies are generic.
- **Console:** `0600` socket in a private per-uid `0700` directory, peer-uid
  authorized; guest output is control-byte sanitized unless `--raw`; input
  (root-equivalent) is off unless `console_allow_write`.

## Dependencies

nano vendors no unkernel code or artifacts and has no Cargo dependency on it; it
references the SDK only as an API contract (`createKernel`, `BlockDevice`,
`vm.fetch`/`write`/`onOutput`/`exited`, the `kwroot` erofs layout). The operator
supplies the kernel wasm, loader bundle, and distro images. unkernel is
`MIT AND GPL-2.0-only` (SDK MIT; the kernel is GPL-2.0). See `docs/wasm-vm.md`.
