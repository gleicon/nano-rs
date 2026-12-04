# Feasibility: Booting unkernel (Linux-in-WASM) on a nano-rs appliance worker

**Status:** Feasibility spike — not approved, not scheduled.
**Date:** 2026-11-28
**Scope:** Can nano-rs host unkernel (a real Linux kernel compiled to WebAssembly) inside a V8 isolate, as a new "appliance" class of worker that exposes a headless Linux machine?

---

## 1. Verdict

Plausible if nano grows a **browser shape**: nano is the browser process, each unkernel instance is a **tab** (its own isolate/heap/event-loop/thread, in its own sandboxed process). See §15 for the preferred framing — this supersedes the "appliance"/"microVM" language used earlier in the doc. A browser tab is a V8 isolate plus host APIs; nano-rs workers are V8 isolates with a *different, smaller* host API surface. unkernel needs only a narrow slice of the browser's surface for a headless shell, and nano-rs already has the hardest-to-fake part (a long-lived isolate driven by a duplex byte stream — the WebSocket worker path).

The feasibility gates to **one** unknown: JSPI (`WebAssembly.Suspending`) must actually work in nano-rs's rusty_v8 (V8 15.2) build. Everything else is bounded engineering.

---

## 2. What unkernel is (grounded in its docs)

Sources: [intro](https://docs.unkernel.dev/), [getting started](https://docs.unkernel.dev/raw/sdk.md), [boot options](https://docs.unkernel.dev/raw/sdk/options.md), [workers/SMP](https://docs.unkernel.dev/raw/sdk/worker.md), [network](https://docs.unkernel.dev/raw/sdk/network.md), [vsock](https://docs.unkernel.dev/raw/sdk/vsock.md), [disks](https://docs.unkernel.dev/raw/sdk/disks.md), [console](https://docs.unkernel.dev/raw/sdk/console.md), [mounts](https://docs.unkernel.dev/raw/sdk/mounts.md).

- **Linux 7.x compiled to a single `.wasm` module with a real MMU** (`arch/wasm` with page tables). Kernel code (syscalls, scheduler, memory management, ext4, TCP/IP) is compiled WASM, not emulated.
- **User programs run on `kwemu`**, an aarch64 CPU (written in Zig) linked into the kernel. Unmodified aarch64 Alpine/Debian binaries run as-is.
- **Task switching uses JSPI** (`WebAssembly.Suspending`, JS Promise Integration). This is how the kernel gets suspendable/resumable stacks. **Hard requirement.**
- **Requirements (docs):** Node 24+, or Chrome/Edge 137+, Firefox 153+, Safari 27+ — i.e. a runtime with JSPI.
- **Distribution:** `npm install unkernel`, MIT-licensed, zero-dependency TypeScript SDK. Same `unkernel.wasm` (~10 MB) runs in Node and browsers. `createKernel({ kernel })` accepts a URL, bytes, a `Response`, or a `WebAssembly.Module`.
- **Minimal boot:** `createKernel()` with no `distro` boots a bundled busybox base shell — no download, in-memory root fs, no network.
- **Memory:** `memoryMiB` boot option; example uses `1024`. SMP adds ~9 MiB guest memory per CPU.
- **Threading:** `worker: true` is **optional and experimental**. SMP (`cpus: N`) needs Web Workers + `SharedArrayBuffer` + cross-origin isolation. The default single-CPU inline path needs none of that.

---

## 3. Why nano-rs is a candidate host

The "tab = isolate" observation is the crux. What a browser tab provides that bare rusty_v8 does not, *for a headless unkernel shell*, reduces to four things:

1. JSPI / stack switching enabled.
2. Enough growable WASM linear memory (hundreds of MB).
3. A persistent promise/event-loop pump that is never force-terminated.
4. A couple of console I/O callbacks.

nano-rs already has a persistent-isolate, duplex-byte-stream worker: the WebSocket path (`src/worker/pool.rs:511` `'requests: loop`, idle-timeout, isolate reused across messages). That is structurally `vm.write()` / `onOutput()`. The rest is lifting self-imposed caps and enabling a flag.

---

## 4. The four changes (the "knobs"), grounded in code

| # | Change | Where today | Required for unkernel |
|---|--------|-------------|------------------------|
| 1 | ~~**Enable JSPI**~~ **CLEARED** | n/a | **VERIFIED 2026-11-28** (`examples/jspi_probe.rs`, v8 crate 152.2.0): `WebAssembly.Suspending` and `WebAssembly.promising` are present **by default, no flag** — JSPI shipped stable before V8 15.2, so `--experimental-wasm-jspi` is now unrecognized. Not compiled out. Surface GO. Functional suspend/resume round-trip still to be confirmed when `unkernel.wasm` first boots (it exercises JSPI for real). |
| 2 | **Raise memory caps** | `HEAP_SIZE_BYTES_PER_ISOLATE = 128 MB` (`src/v8/isolate.rs:197`, hard cap via `CreateParams::heap_limits`); `LINEAR_MEMORY_PAGES_MAX = 512` = 32 MiB (`src/limits.rs:161`) | Appliance worker needs ~256 MB–1 GB growable. New per-class limit. Note: WASM linear memory is an ArrayBuffer backing store whose accounting vs. the GC `heap_limits` ceiling is not 1:1 — raising one may not be enough; the `near_heap_limit` callback (`src/v8/isolate.rs:533`) interplay with a ~1 GB linear memory needs testing to avoid spurious OOM. |
| 3 | **Persistent event loop (redesign, not a toggle)** | Request-scoped isolates + `CpuTimeoutGuard` → `terminate_execution()` (`src/worker/pool.rs:737`); the pump **drives a single promise to settle** then returns (`src/runtime/async_support.rs`) | A booted shell idles waiting for input: its JSPI suspension resolves only on an *external* event (keystroke, timer, I/O). nano's settle-one-promise pump has no timer queue and no external-wakeup path, so it would spin or stall. This needs a real event loop (timer heap + wakeable queue + microtasks), not just "pump continuously + disable timeout." |
| 4 | **WASM module caps — continuous, not one-time** | `MODULE_SIZE_BYTES_MAX = 10 MB` (`src/limits.rs:154`); import/export count caps (`src/wasm/js_api.rs`) | `unkernel.wasm` is ~10 MB and import-heavy, so the initial compile hits the wall. **Worse:** kwemu is a JIT that *"compiles hot aarch64 code to wasm while it runs"* — the guest emits new WASM modules continuously at runtime, each hitting these caps and nano's compile path. Caps can't just be exempted once; this is a live dynamic-codegen channel driven by guest code. |

---

## 5. New worker class: "appliance isolate"

- One kernel per isolate per thread (docs: *"Only one kernel can run per thread"*). This is **not** the packed edge model — density is intentionally traded away.
- Long-lived: boots once, lives for a session, torn down on `poweroff` / idle / explicit stop.
- Hundreds of MB resident + a pinned thread per instance. Capacity planning is VM-like, not function-like.
- Boot path: feed `unkernel.wasm` bytes (via VFS) → `createKernel({ kernel: bytes })` → bundled busybox shell, no distro, no net. Add distro / net / disk as separate opt-in capabilities.

---

## 6. Access model

No SSH by default. The host↔guest channel **is the SDK**, as JS in the same isolate:

- `vm.spawn()` → login shell on a pty (duplex streams, `resize`, `kill`).
- `vm.exec(cmd, args)` → one-shot on pipes.
- `vm.output` / `vm.write()` → raw console.

Exposed to a client by bridging nano's WebSocket worker to the pty:

```
client WS  ⇄  nano appliance-worker  ⇄  vm.spawn() pty
```

This is a web terminal (xterm.js / wterm). **Auth terminates at nano's edge**, not in the guest.

### SSH, two options

- **A — no sshd:** WS→pty *is* the shell. Simplest; auth at nano.
- **B — real sshd in guest:** run `sshd` on guest `127.0.0.1:22`, reach it over vsock. The guest has **no inbound TCP**, so nano is the jump host:
  ```
  client :22  ⇄  nano  ⇄  vm.connect(22)  ⇄  guest sshd @127.0.0.1:22
  ```
  `vm.connect(port)` is a TCP stream to guest loopback over vsock (no network). The unkernel CLI's `--forward HOSTPORT:GUESTPORT` already implements this bridge. Real SSH auth terminates in-guest.

---

## 7. Networking model

**Outbound (guest → internet):** the guest runs Linux's own TCP/IP stack and needs a *backend* the embedder supplies. Docs: *"Any object with `connect` and `lookup` methods can carry the guest's TCP and DNS."* So egress is a policy choice, not fixed:

- raw-socket backend → arbitrary outbound TCP.
- fetch-backed `connect` → HTTP(S) egress only.
- `wispBackend(wss://)` → TCP tunneled through a proxy.

Wire the backend to nano's existing outbound policy/allowlist. "Only fetch" is the safe default, not a limitation.

**Caveat (grounded in code):** nano has **no raw-TCP egress primitive today** — outbound is `reqwest` with `rustls-tls`, HTTP(S) only (`Cargo.toml:139`). An HTTP-only backend reuses that. An arbitrary-TCP backend (what a real Linux distro's `apt`/`apk`/`ssh`/`git` want) is a **new** socket capability plus the full SSRF allowlist machinery — not "wire up what exists."

Egress limits (docs): no IPv6, no UDP except DHCP/DNS.

**Inbound (internet → guest):** none, ever, directly (docs: *"no inbound connections"*). Publish a guest server with nano as reverse proxy over vsock:

```
public HTTP  →  nano worker  →  vm.fetch("http://localhost:PORT/")  →  guest
```

The guest is never addressable on the network. All ingress is mediated vsock.

---

## 8. How it works in a tab (and why nano has it easier)

Tab isolation is *why* unkernel has backend indirection:

- A tab cannot open raw TCP → outbound uses `wispBackend` over WebSocket to an external **Wisp proxy** that touches the internet; the tab only speaks WS.
- A tab cannot accept inbound → guest servers reachable only via `vm.connect`/`vm.fetch` inside that tab's JS.
- Disk images: `fetch` range-requests + IndexedDB for writes.

So a tab's Linux has real packets that exit through JS, never the tab's raw network. **nano-rs is server-side and less sandboxed than a tab: it can open real sockets itself.** nano therefore *is* the proxy a tab would have to borrow — the guest's `connect`/`lookup` binds straight to nano egress, no Wisp hop. nano is host + egress + ingress-reverse-proxy in one process. Simpler and faster than the browser path.

---

## 9. Security model

**Top risk — V8 escape surface (this is the likely multi-tenant kill criterion).** An edge worker runs *trusted* JS. An appliance worker runs an *attacker-controlled* full Linux: the user has root in the guest and is actively exercising V8's WASM engine, including kwemu's runtime JIT that emits WASM continuously (§4.4). That is a vastly larger and more hostile V8 fuzzing surface than nano's normal workload. V8 is the only wall between guest-root and host — and we just shipped a security release for CVE-2026-85046, a V8 type-confusion RCE. A V8 escape here is cross-tenant host compromise. Conclusion: an appliance isolate should be treated as **single-tenant / strongly host-isolated** (own process, own cgroup, ideally own VM), not packed beside other tenants on shared V8.

Then two operational controls:

1. **Egress backend allowlist.** A raw-TCP backend turns every guest into a full network client — an SSRF and egress-abuse engine. Destinations must be allowlisted in the backend's `connect`. HTTP-only (fetch-backed) is the conservative default.
2. **Edge auth on the WS/terminal bridge.** Because ssh/http ingress is bridged through nano, nano's WebSocket auth is the only gate in front of a root-capable shell (distro images give `user` passwordless `sudo`; the base shell is root). Weak WS auth = published root.

Additional surface: JSPI stack switching is newer V8 machinery (new attack surface); a per-instance kernel with hundreds of MB is a memory-exhaustion and noisy-neighbor vector; one appliance pins one OS thread (nano's worker threads are std threads on mpsc, not tokio tasks — `src/worker/pool.rs`), so appliances need a **separate thread pool** or they starve edge workers; `stop()` does not shut down cleanly (prefer `poweroff`), so lifecycle leaks are possible; `panic = "abort"` (release profile) means a kernel-triggered panic takes the whole process down, not just the instance.

---

## 10. Open questions / MUST-VERIFY

- **[BLOCKER] JSPI in rusty_v8 152 / V8 15.2:** present? on by default or behind `--experimental-wasm-jspi`? Does rusty_v8 expose the suspender types? Everything gates on this. Verify with a minimal `WebAssembly.Suspending` probe before any other work.
- Does nano's single-promise pump (`async_support.rs`) correctly service JSPI suspensions, or does continuous pumping need a redesign?
- Real resident memory and boot time for the base shell inside a server isolate (docs quote ~0.3 s *after node launches* and ~10 MB download — not measured under nano).
- `panic = "abort"` release profile + a long-lived kernel: crash blast radius and isolation from other workers.
- Does `createKernel` on the `unkernel/web` entry touch browser globals (`WebSocket`, `IndexedDB`, `fetch`) during a *minimal* boot, or only on opt-in paths? If it does, which globals must be shimmed vs. bypassed by feeding kernel bytes directly.
- Snapshot/cold-start: can a booted kernel be checkpointed into a sliver-like artifact, or is every boot cold?

---

## 11. Rough phasing

1. **Spike:** JSPI probe in nano's V8. Go/no-go.
2. **Boot:** appliance worker class; feed `unkernel.wasm`; reach busybox shell over existing WS path; measure memory/boot.
3. **Terminal:** `vm.spawn()` pty ⇄ WS, xterm.js front-end, edge auth.
4. **Egress:** `connect`/`lookup` backend bound to nano allowlist (HTTP-only first).
5. **Persistence + distro:** data disk / distro image via VFS (incl. S3 backend); ingress reverse-proxy via `vm.fetch`.
6. **Optional:** sshd-in-guest bridge; SMP (needs SAB + threads — large).

## 12. Kill criteria

- JSPI compiled out of the pinned rusty_v8 build and not rebuildable → **stop**.
- Multi-tenant requirement with shared-process V8 → **stop** (see §9: attacker-root guest on shared V8 is unacceptable escape surface). Only viable single-tenant / host-isolated.
- Per-instance memory or thread cost makes the economics worse than a microVM (Firecracker) for the same isolation → prefer the microVM; unkernel's edge is the browser/in-isolate niche, not server density.
- Event-loop redesign (§4.3) balloons into rewriting nano's async core → reassess vs. just embedding unkernel under Node.

---

## 13. Exploration item B: function/microVM executor (lambdas, not huge binaries)

**Question:** instead of one big persistent Linux box, can the same substrate run *small, isolated binaries / "containers" as functions* — a KVM-less microVM at ~128–256 MB — with nano routing traffic to it? Is this in nano's scope or a separate project?

### 13.1 The lean shape

- unkernel boots the **bundled busybox base** (no distro, ~10 MB wasm, in-memory root fs, no network) and can `exec` a single static **aarch64** ELF. That is the "function" shape: boot → run handler → capture output → tear down or keep warm.
- ~128 MB guest is plausible for **one static musl/Go binary**. It is **not** enough for a package-managed distro. So: "run an isolated binary as a lambda" = yes; "run an arbitrary OCI image with apt/apk" = needs more RAM and a rootfs.

### 13.2 "Container" means two different things here

1. **In-guest OCI isolation** (namespaces, cgroups, overlayfs — the kernel has them, docs: *"enough for systemd to boot Ubuntu to multi-user.target"*). This isolates **guest processes from each other**, not the **host from the guest**. Host isolation is the V8/WASM boundary, full stop. Running a real OCI runtime (`runc`) inside buys nothing for host safety and is heavy — skip it.
2. **"Container image" as packaging.** Feed the image's aarch64 rootfs as the guest root — either a `BlockDevice` of your own as root (`cmdline root=/dev/wda rw`, docs §Disks) or a 9p/object-tree mount (`MemoryFs`, docs §Mounts) — and `exec` the entrypoint. No OCI engine needed. This is the practical "boot a container" path.

### 13.3 Performance note: no hardware virt needed

> Framing superseded by §15 (browser/tab model). Retained only as a performance comparison.

Firecracker / AWS-Lambda microVMs need `/dev/kvm` (hardware virt). unkernel-in-V8 needs **none** — it runs anywhere V8 runs: nested inside containers, inside other clouds, on a dev laptop. Cold start ~0.3 s + a warm pool.

Costs: CPU-bound work is *"well behind native"* (docs); userspace is **aarch64-only** (x86 binaries need the image rebuilt for arm64); and the V8-escape surface of §9 still applies in full (guest code is attacker-controlled).

### 13.4 Does nano's proxy / vhost help? Yes — directly

nano already has `VirtualHostRouter`: Host-header → `RouteTarget` dispatch, exact-match with a default fallback (`src/http/router.rs`, `src/http/mod.rs:7` *"Virtual host routing by hostname"*). A function-microVM is just a **new `RouteTarget` whose handler reverse-proxies into the guest** over the §6–7 seam:

```
request → nano: TLS + auth + vhost match (exists today)
        → warm-or-boot microVM instance for that host
        → vm.fetch("http://localhost:PORT/")  (ingress over vsock, §7)
        → guest handler → Response → client
```

So "direct traffic to the booted container" is **not far-fetched** — it is the router nano already has, with a new backend target. This is the strongest reuse argument.

### 13.5 In nano, or a separate project? — nano itself, browser-shaped (see §15)

Not a separate project. nano **itself** becomes browser-shaped: the control+data plane (`VirtualHostRouter`, TLS, auth, tenancy, VFS/S3, metrics, WS, reverse-proxy seam) is the *browser process*, and each instance is a *tab* that nano spawns and supervises. The trust boundary between tabs is an OS process (Chrome Site Isolation), still the same `nano-rs` binary in a tab role — not a different codebase. Full model in §15.

### 13.6 Open questions (item B)

- Real floor: smallest guest memory that boots base + execs a trivial static arm64 binary, measured under nano (not the browser's ~0.3 s figure).
- Boot-vs-warm economics: can a booted-and-waiting kernel be snapshotted (sliver-style) so each invocation isn't a cold boot? (See §10 — V8/WASM state checkpoint is likely CRIU-hard.)
- Per-invocation teardown cost and memory reclamation (`stop()` is unclean; `poweroff` is per-boot).
- aarch64-only userspace: acceptable constraint, or a blocker for the target workloads?
- Does splitting the executor into its own process lose enough of nano's in-process `vm.fetch` speed that a network hop dominates the ~0.3 s budget?

---

## 14. Implementation strategy: a minimal host shim, not a fake tab

The natural instinct is "build a headless tab — mock every browser/Node global and let unkernel think it is a JS environment." Reframe it: **shim the minimal required surface and inject real capabilities; do not emulate the browser.**

### 14.1 Why not mock the whole tab

A full tab mock re-creates exactly the weight and attack surface §4/§9 argue against: `Worker`, `SharedArrayBuffer`, `Atomics`, `IndexedDB`, WebGL/WebGPU, DOM. None are needed for a headless shell or a function.

The SDK is designed for **capability injection**, so those transports never have to exist:

- `kernel: <bytes>` — feed `unkernel.wasm` from VFS, skip URL/`fetch` loading.
- `net: { connect, lookup }` — a native backend bound to nano egress policy; skips `WebSocket`/Wisp and `IndexedDB`.
- `disk:` a `BlockDevice` of your own (backed by VFS/S3); skips `openHttpDisk`/`IndexedDB`.
- `mounts:` an object tree / `MemoryFs` / custom `Fs`; skips `nodeFs`.
- no `worker`, no `cpus` → skips `Worker` + `SharedArrayBuffer` + cross-origin isolation.

Target the `unkernel/web` entry (not `unkernel/node`, which pulls `fs`/`worker_threads`/`perf_hooks`).

### 14.2 What the shim actually is

Minimal ECMAScript + WHATWG globals + injected backends. nano already provides most (verified by grep): `Response`/`Request`, `ReadableStream`/`WritableStream`, `TextEncoder`/`TextDecoder`, `setTimeout`, `structuredClone`, `performance.now`.

Remaining gap (not mocks — real implementations):

1. **JSPI** — `WebAssembly.Suspending` / `promising`. **CLEARED** (§17.1): present and functional.
2. **A correct event loop** (§4.3) — timer heap + microtask checkpoint + external wakeup. Still the main open integration risk; unkernel uses `setTimeout` (×34) and `queueMicrotask` (×19), so nano's pump must service timers, not just microtasks.
3. **The actual shim is TWO globals** (measured 2026-11-28 by tracing host-global access on a no-backend `web.mjs` boot under Node — see §17.1b):

   ```js
   globalThis.navigator = globalThis.navigator || {};                         // navigator read ONLY for navigator.gpu → undefined → no WebGPU
   globalThis.queueMicrotask = globalThis.queueMicrotask || (f => Promise.resolve().then(f));
   ```

   Everything else the boot touches — `TextEncoder`/`TextDecoder`, `setTimeout`/`clearTimeout`, `performance`, `crypto`/`getRandomValues` — nano's runtime already provides (verified by grep in `src/runtime/`). `fetch` is avoided entirely by passing the kernel as bytes (`createKernel({ kernel })`).

### 14.3 Do not bypass the SDK

Hand-binding `unkernel.wasm`'s imports directly in Rust couples to unkernel's internal import ABI, which the SDK abstracts and which can change between versions. The SDK is MIT, zero-dependency, and version-matched to the wasm. A thin shim *under* the SDK is more maintainable than reverse-engineering imports.

### 14.4 Correctness warning

A shim that only satisfies `typeof` / feature-detection but behaves wrong is worse than a missing one. A Streams polyfill with broken backpressure, a coarse `performance.now`, or an event loop that violates microtask ordering will make a real Linux kernel misbehave in subtle, hard-to-diagnose ways. These must be behaviorally exact, not stubs.

---

## 15. Preferred framing: nano as a browser, instances as tabs (supersedes "microVM"/"appliance")

The right mental model is **not** a microVM. It is a browser. nano *is* the browser; each unkernel instance is a tab. This is nano itself growing a browser shape, not a separate product.

### 15.1 The mapping

| Chrome | nano |
|--------|------|
| browser process (`chrome.exe`) | nano control + data plane: `VirtualHostRouter`, TLS, auth, tenancy, metrics, supervision |
| tab dispatch | `VirtualHostRouter` Host-header → tab (`src/http/router.rs`) |
| renderer process (one per tab/site) | one unkernel instance = one V8 isolate + heap + event loop + OS thread(s) |
| network service / socket broker | the egress backend (`{ connect, lookup }`), bound to nano policy |
| browser ↔ renderer IPC (Mojo) | `vm.fetch` / `vm.connect` (ingress) + console streams; cross-process = a local socket/pipe |
| GPU/storage service | VFS / S3 as `BlockDevice` and mounts |

### 15.2 The one correction: tabs are processes, not just threads

A faithful Chrome model is **process-per-tab**. Chrome went multi-process in 2008 and added **Site Isolation** in 2018 for precisely the §9 threat: hostile page code plus a renderer/V8 compromise must never reach another tab (Spectre, UXSS). So the analogy *argues for* isolating each instance in its own sandboxed OS process.

- **Intra-tab = threads** (what "thread etc etc" means): the isolate thread + the kernel event-loop pump, plus optional worker threads. Fine, expected.
- **Inter-tab = process**: the trust boundary between two tenants' tabs is an OS process, spawned and supervised by the browser-process role. Delivered as a **fork** (see §16), sharing a `nano-core` crate rather than living in the upstream `nano-rs` binary.

### 15.3 If you insist on threads-only, one process

That is **pre-2018 Chrome**. Every tab shares one address space, so a single V8/WASM escape (and guest code here is attacker-controlled, actively driving the WASM JIT — §4.4, §9) compromises **every** tenant in the process. We just shipped a fix for CVE-2026-85046, a V8 type-confusion RCE, which is exactly this class. Recorded as an option; **not recommended**. Acceptable only if a tab role is declared single-tenant (one customer per process anyway).

### 15.4 What this buys

- It drops the "microVM" baggage (image formats, OCI, Firecracker comparisons) the team does not want. The unit is a *tab*, booted from `unkernel.wasm` + the §14 host shim.
- It reuses nano's existing strengths unchanged: routing, TLS, auth, tenancy, VFS, metrics.
- The only genuinely new nano machinery is: a **tab supervisor** (spawn/health/teardown of tab processes), the **IPC transport** (browser-process ↔ tab), the §14 host shim, and the §4 knobs (JSPI, memory, event loop, WASM caps) inside the tab role.

### 15.5 Revised build order

1. JSPI probe (§10) — unchanged go/no-go.
2. Single in-process tab: shim + boot `unkernel.wasm` to busybox; measure.
3. Promote the tab to its own `--role=tab` process; add the supervisor + IPC.
4. Wire `VirtualHostRouter` → tab, and `vm.fetch` ingress back.
5. Egress backend on nano policy; VFS-backed disk/mounts.
6. Warm pool + (if possible) boot snapshot.

---

## 16. Delivery vehicle: a fork sharing a core crate (decided)

The tab worker ships as a **fork**, not an in-tree role of upstream `nano-rs`. This is a deliberate decision, and it resolves the §9 tension cleanly: upstream nano stays a hardened, trusted-JS multi-tenant edge runtime; the fork is free to diverge the core — global JSPI flag, large/growable memory, a rebuilt event loop (§4.3), dropped WASM import/export/size caps (§4.4), and removal of the request/CPU-timeout model — without putting the edge runtime at risk.

### 16.1 Soft fork, not a copy

A hard copy-paste fork rots: every upstream security fix (e.g. the CVE-2026-85046 V8 bump) must be merged by hand forever. Instead, **extract a shared `nano-core` crate before forking** — V8 platform init (`src/v8/platform.rs`), the isolate wrapper (`src/v8/isolate.rs`), VFS, sliver, and optionally the router — and have both upstream nano and the fork depend on it. A V8 bump then lands in one place.

- **Shared (`nano-core`):** V8 embedding, VFS/S3, sliver, metrics, router primitives.
- **Upstream `nano-rs`:** the edge/request plane, tenant JS runtime, Web-API surface, caps.
- **Fork only:** tab supervisor, browser↔tab IPC, the §14 host shim, the §4 knobs applied globally, the unkernel integration.

### 16.2 Inverted security cadence (warning)

A tab runs **attacker-controlled Linux that actively drives V8's WASM JIT** (§4.4, §9). That is a *larger* V8-CVE exposure than nano's trusted-JS workload — so the fork must track V8 security releases **faster** than upstream, not slower. "Fork and forget" is a security liability here. The shared `nano-core` crate is what makes fast tracking affordable: pin and bump V8 once, both consumers inherit it.

### 16.3 What the fork does *not* get to skip

Forking removes the "don't contaminate trusted edge JS" concern. It does **not** remove process-per-tab isolation **between tenants** (§15.2): two customers' tabs still need separate sandboxed processes within the fork. The fork changes the lineage, not the isolation requirement.

---

## 17. Resolved decisions (`/ds-grill-me`, 2026-11-28)

The grill fixed the product shape: **unkernel as a work model to run a user's OCI image as a non-JS/WASM function on nano.** Each row is a settled decision; the rationale is the one-liner.

| Decision | Resolved | Rationale |
|---|---|---|
| **Workload** | Run a user's **OCI image** that answers HTTP or produces output — a "function not written in WASM/JS for nano" | The unit people want is a container, not a terminal sandbox |
| **Lifecycle** | Warm, **scale-to-zero** | Function economics without per-request boot; keeps the §10 snapshot problem off the critical path |
| **Request contract** | Manifest declares `server` (listens on `$PORT`, nano reverse-proxies via `vm.fetch`) or `exec` (stdin/stdout); **`server` ships first** | `server` runs unmodified images; `exec` is a thin later add |
| **Image model** | OCI/arm64 → flattened to an **overlay rootfs** (shared base-layer cache) → **unkernel supplies the kernel** | "Docker image" and "distro+app" are one primitive: rootfs + entrypoint. Guest never ships a kernel or bootloader |
| **State** | **Stateless v1**; durable disk (kwdata → S3 via nano VFS) a **modular seam** added later | Stateless is simplest; durability is config, designed not to require rework |
| **Memory** | Per-manifest, **default 256 MB, platform max ~1 GB** | A real OCI server under emulated aarch64 OOMs at 128 MB; the author sizes it |
| **Egress** | **Default-deny + allowlist, HTTPS-first** via nano's existing `fetch` + `SsrfGuardResolver` (`src/runtime/fetch.rs`); **never `directBackend`**; raw TCP later, allowlisted | nano plays unkernel's Wisp-proxy role — the single policy chokepoint; the guest gets no raw host sockets |
| **Concurrency** | Per-tab cap (~10, manifest) + **horizontal autoscale**; one image → pool of 0..N tab processes | kwemu is single-CPU; scale out with more tabs (Cloud Run model) |
| **Isolation** | **One sandboxed OS process per tab**; cross-tenant tabs never share a process | Forced by unkernel ("one kernel per thread") + Site Isolation (§15.2) + attacker-controlled images |
| **Control plane** | nano front (TLS/auth/vhost) —IPC→ **fork supervisor daemon** → spawns tab processes; primitives in `nano-core`; **nano never spawns a tab** | Keeps ingress on nano, moves attacker-image spawning out of nano's hardened process (§9) |
| **Cold start** | Default `minInstances=0` (true zero); per-image `minInstances≥1` override; autoscale above | Cold start = kernel boot **+ the image's own app startup**, so the author trades cost vs. tail latency |
| **Delivery** | **Fork** sharing the `nano-core` crate (§16); **inverted V8 security cadence** | Fork runs attacker-driven JIT → must track V8 CVEs *faster* than upstream nano |

### 17.1 Gating prerequisite — CLEARED (surface **and** functional)

**JSPI works in the pinned rusty_v8 (v8 152.2.0 / V8 15.2), by default, no flag.** Verified 2026-11-28 on the `spike/unkernel-wasm-vm` branch:

1. **Surface** — `examples/jspi_probe.rs`: `WebAssembly.Suspending` and `WebAssembly.promising` are `"function"`. The old `--experimental-wasm-jspi` flag is unrecognized (JSPI shipped stable before 15.2).
2. **Functional** — `unkernel.wasm` (0.2.0) booted to a busybox shell under Node 25.9, ran `uname -a` → `Linux unkernel 7.3.4+ … aarch64`, clean `poweroff`, **~2.15 s** total (node start + 11.8 MB wasm compile + boot). unkernel cannot boot without working JSPI, so this exercises suspend/resume for real.

Go/no-go = **GO.** Same V8 15.2 runs in Node and in nano's rusty_v8, so JSPI behaves identically in-process.

### 17.1a Package audit (for §14 shim design)

`npm pack unkernel` → `unkernel-0.2.0`, MIT. `dist/unkernel.wasm` = **11.8 MB** (over nano's `MODULE_SIZE_BYTES_MAX` = 10 MB — §4.4 cap must rise for the tab role). Entry points: `dist/web.mjs` (browser), `dist/node.mjs` (Node). Static global references in `web.mjs` (counts, **not** yet filtered to the minimal-boot path): `Atomics` 281, `SharedArrayBuffer` 30, `Worker` 19, `indexedDB`/`IndexedDB` 25, `WebGL/WebGL2/WebGPU` 55, `MessageChannel` 6, `WebSocket` 1, plus `ReadableStream`/`WritableStream`, `TextEncoder`/`TextDecoder`, `performance.now` 82, `queueMicrotask` 19, `setTimeout` 34. The heavy ones (Atomics/SAB/Worker/WebGL/IndexedDB) are expected to sit on optional paths (worker/SMP/graphics/http-disk); **open task (§17.2): trace which globals the no-backend `createKernel()` path actually hits** before sizing the shim — the Node minimal boot above needed none of the host backends (`kwnet/kwfb/kwshm/kwinput: no host*`).

### 17.1c In-nano boot — DONE (the decisive milestone)

**unkernel booted inside a real nano rusty_v8 isolate** (not Node), 2026-11-28, via `examples/unkernel_boot.rs` on the spike branch: ran `echo NANO_GUEST_OK; uname -m` → `aarch64`, clean `poweroff` (`{code:0,reason:"halt"}`). This proves the whole stack in nano's actual engine: JSPI, the 11.8 MB wasm fed as a global `ArrayBuffer` from Rust, the host shim, and a working event loop.

**Event loop that worked** (§4.3 answered): a plain loop of — fire due timers, `pump_message_loop` ×50, `perform_microtask_checkpoint` — until a `__done` global flips. No timer *heap* needed for the headless path; a `Vec` of `(id, fire_at, Global<Function>)` fired per iteration sufficed. The scheduler's zero-delay yield goes through `MessageChannel` → `setTimeout(…,0)` → next pump.

**The actual working shim** (bigger than the §17.1b static trace, which missed timing-dependent globals): Rust host fns `performance.now`/`getRandomValues`/`setTimeout`/`clearTimeout`/console, plus a JS prelude providing `navigator` `{}`, `performance.timeOrigin` (**required** — `BigInt(NaN)` crash without it, `core.mjs:22533`), a minimal `URL` (eager default-kernel URL, result unused), `queueMicrotask`, `MessageChannel` (scheduler yield), and UTF-8 `TextEncoder`/`TextDecoder`. In the productized fork these map to nano's real `URL`/`crypto`/`performance`/`TextEncoder` (via `bind_all`, minus its WASM-size cap), leaving `navigator`+`queueMicrotask`+`MessageChannel` as the only genuine additions. Confirms §9/§4's "browser rebuild" fear was unfounded: the headless shim is small.

### 17.1d Container-runner — exec mode DONE, server mode proven (Node)

On the booted base kernel (busybox, 305 applets, no distro — the "no full distro" path the user wanted), `examples/unkernel_boot.rs` runs an arbitrary guest command (`CMD` env) and captures output. Verified in nano's V8: `sha256sum /bin/busybox`, `cat /proc/cpuinfo`, `head -c 8 /dev/urandom | od` — real Linux syscalls, uid 0, nproc 1, clean exit `{code:0}`. This is the **`exec` contract** (§17 request model) running in nano.

The **`server` contract** (HTTP in via `vm.fetch`, §7/§13.4) is proven end-to-end under Node: a guest `nc` one-shot responder on `:8080`, `vm.fetch("http://localhost:8080/")` → `200 "hello-from-guest"`. In-nano it additionally needs `ReadableStream`/`WritableStream` on the `vm.fetch` path — which nano already provides via `bind_streams`; re-polyfilling them in the bare harness adds no feasibility signal, so server-mode-in-nano is a productization step (switch the harness to nano's `bind_all`, minus the WASM-size cap), not an open feasibility risk.

### 17.1b Minimal-boot global trace — DONE

Traced host-global access on a no-backend `web.mjs` `createKernel({ kernel })` boot (bytes, no fetch) under Node 25.9; it booted busybox and powered off clean. **The only host globals touched:** `TextEncoder`, `TextDecoder`, `setTimeout`, `clearTimeout`, `queueMicrotask`, `performance`, `crypto`, `navigator`. **Never touched:** `Worker`, `indexedDB`, `WebSocket`, `document`, `window`, `self`, `MessageChannel`, `WebGL*`, `GPU`, `requestAnimationFrame`, `fetch`, `ReadableStream`/`WritableStream`, `structuredClone`, `localStorage`. `navigator` is read only as `navigator.gpu`. Net shim delta over nano today: **`queueMicrotask` + a `navigator` stub** (§14.2). This confirms the browser-rebuild fear in §9/§4 was unfounded for the headless path.

### 17.2 Sub-branches still open (next level down)

- Manifest schema (fields, mode/port/memory/egress/minInstances).
- IPC transport between nano front and the supervisor daemon (unix socket + wire protocol).
- Where the OCI pull → flatten → erofs pipeline runs (supervisor vs. a separate deploy step).
- `exec`-mode I/O protocol details.
- Autoscale parameters (per-tab cap, idle-to-zero timeout, scale-up trigger).
- **Debug console (note):** do not build a fake serial console — unkernel's `vm.output`/`onOutput` *is* the guest serial console (hvc0: boot log + shell), and `ConsoleRouter` separates kernel-log from program output. Plan: retain the console stream per instance in a ring buffer behind an admin/debug peek (passive debug); add a live `vm.spawn()` pty-over-WS attach only if interactive debugging is wanted. The log is enough as long as it *is* the retained per-instance console stream.

## 18. Implemented state and deliberate constraints (`wasm-vm` feature)

The `wasm-vm` worker is built with `--features wasm-vm`. This section records
what is implemented and the two boundaries that are *decisions*, not unfinished
work, so a reviewer does not read them as gaps.

### 18.1 Built

- **Exec mode** (`TabPool` / `run_tab`): boot-per-request, command output as the
  body.
- **Server mode** (`ResidentGuest`): one guest resident per worker, each request
  a single `vm.fetch` over vsock; lifetime bounds (idle / max-age / max-requests)
  enforced by a timed-receive reaper even with no traffic; eager or lazy boot.
- **Binary-safe request/response** via ArrayBuffer injection + Uint8Array
  read-back (no base64).
- **Multi-value headers** end to end — including multiple `Set-Cookie`, which the
  loader bundle's `Headers` now preserves as a value list and exposes via
  `getSetCookie()` (see 18.3); proven by `tests/tab_worker_live.rs`.
- **Read-only + opt-in read-write operator console** over a `0600` Unix-domain
  control socket in a private per-uid `0700` dir, peer-uid authorized, with
  stateful UTF-8 control-byte sanitization (terminal-escape-injection defense).
- **Loader bundle recipe** — `scripts/build-wasm-vm-bundle.sh` builds the bundle
  reproducibly with a pinned esbuild from an unkernel package; the ~1.5 MB bundle
  and ~12 MB kernel wasm are not committed (they come from the unkernel release).
- **Live integration test** — `tests/tab_worker_live.rs`, opt-in via
  `NANO_WASM_VM_KERNEL` + `NANO_WASM_VM_BUNDLE` (skips and passes without them), covering
  exec, resident server fetch, and the multi-value `Set-Cookie` round trip.

### 18.2 Request/response are buffered, by design — no tab-level streaming

nano's own HTTP model is fully buffered: `NanoRequest.body` and
`NanoResponse.body` are `Option<Bytes>`, and the axum front reads the whole
request body with `to_bytes(...)` before any handler runs and collects the whole
response body after. A tab worker therefore cannot usefully stream bodies or
emit trailers *on its own*: anything it streamed would be re-buffered at the
server boundary that wraps every worker type, JS or wasm-vm. Real streaming is a
mainline-nano change to the core request/response types and the axum handler —
the maturity-critical surface the wasm-vm worker deliberately leaves untouched.
So streaming/trailers are **out of scope for the wasm-vm worker**, not deferred;
a whole-body fetch over vsock is the correct shape here.

### 18.3 The operator console is a single-worker feature

The console fans one byte stream in and out per *pool*, not per guest. With more
than one worker, an attached operator would see N guests' serial output
interleaved and would type into a nondeterministic one — there is no coherent
"the console" for a multi-guest pool. Rather than ship an ambiguous multiplexer,
`config::validate_config` rejects `wasm_vm.console_enabled` together with
`limits.workers > 1`. A resident server guest you attach a console to is the
single-worker case in practice. Per-guest console selection for N>1 workers would
need an addressing scheme (`ATTACH <host>/<worker>`) and is intentionally not
built.

Operator input is delivered to the guest on the next worker tick (≤
`CONSOLE_POLL_MS` while attached), and buffered — bounded — in the hub until
then; this is why an attached console shortens the worker's receive timeout.

### 18.4 Running a real container (distro image)

Without a distro the guest is the base busybox shell. With one it boots a real
container userland: `createKernel({ distro })` mounts an erofs image read-only
under an overlay and runs its init. A tab declares it with `wasm_vm.distro` (a path
to the erofs); nano reads the bytes and the loader bundle wraps them in a
read-only in-memory `BlockDevice` passed to `createKernel`. Total image boot time
is logged when the guest is ready, for benchmarking:

```
resident tab image ready in 414 ms (distro)
```

The image is an unkernel distro (label `kwroot` + an init unkernel runs), not a
bare OCI/docker rootfs. Build one with `scripts/fetch-wasm-vm-distro.sh`:

```
node scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> alpine alpine.erofs
```

Then a manifest that boots Alpine and serves HTTP from inside it (`/` is a
read-only overlay, so serve from a writable path; busybox `nc` ships in the base
image and needs no network):

```json
{
  "apps": [{
    "hostname": "alpine.local",
    "entrypoint": "",
    "wasm_vm": {
      "kernel": "/abs/path/unkernel.wasm",
      "bundle": "/abs/path/unkernel.bundle.fetch.js",
      "distro": "/abs/path/alpine.erofs",
      "command": "echo UP; BODY='hello'; while true; do printf \"HTTP/1.1 200 OK\\r\\nContent-Length: ${#BODY}\\r\\nConnection: close\\r\\n\\r\\n$BODY\" | nc -l -p 8080; done &",
      "mode": "server", "port": 8080,
      "console_enabled": true, "console_allow_write": true, "eager_boot": true
    },
    "limits": { "memory_mb": 512, "workers": 1, "timeout_secs": 60 }
  }],
  "server": { "port": 8100, "host": "127.0.0.1" }
}
```

```
nano-rs run --config nano_tab_alpine.json           # terminal 1 (boots eagerly, logs boot time)
curl -H 'Host: alpine.local' http://127.0.0.1:8100/ # terminal 2 -> hello
nano-rs worker console alpine.local --write --raw    # terminal 3 -> Alpine shell; detach Ctrl-]
```

**Mixing unkernel with your own image.** A distro is just an erofs/ext4 labelled
`kwroot` with an aarch64 user space, a working `/bin/sh`, an executable
`/sbin/init` (or `/usr/local/sbin/kw-init`), and `/usr/lib/kw-distro` naming it.
`scripts/build-distro-erofs.sh` turns an OCI image into one — export the rootfs,
add that glue, `mkfs.erofs -L kwroot`:

```
scripts/build-distro-erofs.sh alpine:3.20 alpinedocker app.erofs   # needs docker + erofs-utils
```

Point `wasm_vm.distro` at `app.erofs` and it boots (verified: a `docker`-built
`alpine:3.20` image boots in nano and serves HTTP). Constraints, by design: the
image must be arm64, must have an init that reaches a console shell (busybox /
alpine / debian / ubuntu do; `FROM scratch` single binaries do not), and the
tab's `command` — not the image's CMD — starts the workload. This boots a real
userland; it is not a container runtime.

**No node, no nano, at build or run time here.** nano boots the result with no
node (pure Rust + V8). The two JS build helpers are offline and optional:
`build-wasm-vm-bundle.sh` (esbuild flattens the loader ESM into one IIFE — a one-time
artifact; nano is not a bundler) and `fetch-wasm-vm-distro.sh` (downloads one of
unkernel's prebuilt distros; a convenience, not required). The distro build above
needs neither.
