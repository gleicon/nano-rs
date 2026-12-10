# wasm-vm architecture

The `wasm-vm` worker runs an unkernel (Linux compiled to WebAssembly) guest
inside a V8 isolate and serves it over HTTP. It is a worker profile alongside the
JavaScript worker, part of the default `nano` build. Operator guide:
`docs/wasm-vm.md`.

## Where things run

One Rust binary, one V8 platform, no node and no docker at run time. Each worker
is a thread with one V8 isolate; a wasm-vm isolate holds a whole Linux guest.

```
┌─ nano process ─────────────────────────────────────────────────────────────────┐
│                                                                                  │
│  tokio HTTP listener ─ router (HandlerType, per hostname)                        │
│      │                                                                           │
│      ├─► JS WorkerPool                                                           │
│      │     worker thread ─ V8 isolate ─ app.js fetch() handler                   │
│      │     (JS runs directly on V8)                                              │
│      │                                                                           │
│      └─► WasmVmPool                                                              │
│            worker thread (!Send, pinned for the guest's life)                    │
│             └ V8 isolate (heap-capped)                                           │
│                └ unkernel loader bundle ─ createKernel({ kernel, distro })       │
│                   └ Linux-in-WASM guest  (kernel + rootfs erofs under RW overlay)│
│                      ├ guest HTTP server      ◄── vm.fetch over vsock (ingress)  │
│                      └ guest TCP/UDP sockets  ──► NetBackend        (egress)     │
│                                                                                  │
│  guest-net tokio runtime (shared, 2 threads)                                     │
│     host TcpStream / UdpSocket  ◄── host fns ◄── NetBackend (shim JS)            │
│     socket events  ──► drained into the owning isolate during its pump           │
│                                                                                  │
└── NetPolicy gate (deny-default): CIDR / hostname / preset + private-metadata ────┘
       │  floor                                                                    
       ▼                                                                           
  public internet / LAN                                                            
```

Boot call path inside one wasm-vm isolate:

```
unkernel loader bundle (defines globalThis.createKernel)
  -> vm = createKernel({ kernel, distro })        (unkernel SDK)
       -> Linux-in-WASM guest + its HTTP server
            <- nano pumps timers + pump_message_loop + microtasks until promises settle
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

## Worker types compared

Both worker kinds are a V8 isolate on a pooled thread; they differ in what runs
inside and how it reaches the network.

| Aspect       | JS worker                    | wasm-vm worker                                  |
|--------------|------------------------------|-------------------------------------------------|
| Runs         | your JS, directly on V8      | a Linux guest (unkernel) compiled to WASM, on V8|
| Unit of work | a `fetch` handler            | a userland (busybox / alpine / debian / …)      |
| Isolation    | V8 isolate                   | V8 isolate + the guest's own kernel/user split  |
| Filesystem   | none (host APIs)             | container rootfs (erofs) under a RW overlay     |
| Processes    | none                         | real PIDs, `/bin/sh`, package managers          |
| Egress       | host fetch / platform APIs   | raw TCP/UDP + DNS via NetBackend, policy-gated  |
| Ingress      | direct call into the handler | `vm.fetch` over vsock into the guest's server   |
| Thread       | pooled worker thread         | one thread pinned for the guest's life (`!Send`)|
| Lifetime     | per request                  | resident (`server`) or per request (`exec`)     |

`WorkerKind` (`src/admin/diagnostics.rs`) tags each in `ps` / `/admin/ps`.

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

## Networking path

Egress is off until `wasm_vm.network` opens it. The guest's own in-WASM TCP/IP
stack hands flows to a JS `NetBackend` (shim) that calls host functions; nano runs
them on a shared tokio runtime and enforces the `NetPolicy` host-side, below the
guest, so the guest cannot bypass it.

```
EGRESS (guest dials out)                   INGRESS (request reaches the guest)
  guest app  connect()/sendto()              HTTP request on nano's listener
    │  in-WASM Linux syscall                    │  router -> WasmVmPool worker
    ▼                                           ▼
  unkernel in-WASM net stack                  nano calls vm.fetch(url, init)
    │  TCP / UDP / DNS, DHCP self-config         │  over the guest's vsock
    ▼                                           ▼
  NetBackend (shim: connect / udp / lookup)   guest's own HTTP server answers
    │  __netConnect / __netUdpOpen / __netLookup  │
    ▼                                           ▼  response read back as bytes,
  host fns -> NetPolicy.allows(proto,ip,port)   nano proxies it to the client
    │  deny -> reset / ECONNREFUSED / no DNS
    ▼  allow (+ hard private/metadata floor)
  tokio TcpStream / UdpSocket -> real network
    events -> per-worker queue -> drained in the pump -> __netDeliver
```

Enforcement (`net_policy.rs`, `net_runtime.rs`):

- **Deny-default.** A flow is allowed only by a CIDR rule, a preset, or a hostname
  rule whose name resolved to that IP at `lookup` time. Hostname rules resolve only
  their own names — never a general resolver channel.
- **Hard floor.** Loopback / RFC1918 / CGNAT / link-local / `169.254.169.254` /
  reserved ranges are refused even under `0.0.0.0/0`, `allow_all`, or a name rule
  that rebinds to one — unless the operator sets `allow_private`.
- **Bounded.** ≤128 live socket tasks per guest, a 10 s connect timeout, a bounded
  event queue (host->guest TCP backpressure), an 8 MiB guest->host write cap, and a
  per-flow UDP send queue that drops on overflow.

## Novel: nano as a virtualization host

nano is a userspace process, not a hypervisor — no KVM, no virtio in Rust, no node,
no docker — yet it gives an unkernel guest the surface of a small VMM. What is
implemented here, distinct from what unkernel provides in-WASM:

- **The isolate is the machine.** A Linux guest has no JS event loop; nano drives it
  by pumping V8 (timers + `pump_message_loop` + microtasks) from the worker thread,
  so a heap-capped `!Send` isolate becomes a long-lived virtual machine.
- **Host-side security-group networking.** Egress is enforced in Rust, below the
  guest's own TCP/IP stack: deny-default, CIDR + hostname + preset rules, a
  private/metadata floor that survives DNS rebinding, TCP flow control both ways,
  and UDP — VMM-style egress firewalling, in-process.
- **vsock ingress without a kernel.** `vm.fetch` bridges host HTTP to the guest's own
  server over the SDK's in-WASM vsock; nano implements no virtio/vsock itself.
- **Boot an OCI image from a URL.** `wasm_vm.distro` takes an `http(s)://` erofs; nano
  fetches it host-side (the isolate has no outbound) and boots it as the rootfs.
- **Snapshot restore.** A resident guest's state is captured and restored
  (`wasm_vm.snapshot_path`) to cut cold start.
- **Operator console.** The guest serial TTY is bridged to a `0600`,
  peer-uid-authorized Unix socket — a hypervisor-style console, read-only unless
  `--write`.

Not a container runtime: it boots a userland and serves HTTP; no image layers at
run time, no orchestration.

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
