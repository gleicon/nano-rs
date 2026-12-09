# wasm-vm worker: running a Linux container in nano

The **wasm-vm** worker boots an unkernel (Linux-in-WASM) guest inside a nano V8
isolate and serves it over HTTP. It is part of the default `nano` build.

Architecture and internals: `docs/wasm-vm-architecture.md`. Runnable example:
`examples/wasm-vm/`.

![nginx container booting in a wasm-vm worker](../website/media/wasm-vm-nginx.gif)

Two modes, set by `wasm_vm.mode`:

- `exec` — each request boots a guest, runs the command, returns its output.
- `server` — one guest stays resident per worker; each request is a single
  `vm.fetch` into the guest's own HTTP server. Add an operator console and a
  distro image here.

nano boots all of this with **no node and no docker at run time** — pure Rust +
V8. The tools below are build-time only, for producing the two inputs a wasm-vm
needs: the loader bundle and (optionally) a distro image.

## How it works

unkernel ships a JavaScript loader whose entry point is the async function
`createKernel(options)`; it compiles and runs the kernel wasm and returns a `vm`
handle. nano drives that SDK from Rust through V8 — it never touches
virtio/vsock directly.

1. `scripts/build-wasm-vm-bundle.sh` flattens unkernel's loader (`dist/web.mjs`)
   into one IIFE that, run as a classic script in a V8 isolate, defines
   `globalThis.createKernel` plus the minimal `Headers`/`Response`/`Request` and
   WHATWG streams the fetch path needs.
2. A wasm-vm worker (`src/worker/wasm_vm/`) creates a heap-capped V8 isolate,
   installs host globals the SDK expects (`setTimeout`, `crypto.getRandomValues`,
   `performance`, `TextEncoder`/`TextDecoder`, `navigator`, `queueMicrotask`,
   `MessageChannel`), loads the bundle, and injects the kernel wasm (and the
   distro erofs, if any) as global `ArrayBuffer`s.
3. The boot script calls the SDK:
   `const vm = await createKernel({ kernel: new Uint8Array(__wasm), distro })`,
   where `distro` is a read-only in-memory `BlockDevice` over the injected erofs
   bytes. Then `vm.onOutput(cb)` streams the guest console and `vm.write(cmd)`
   runs the workload.
4. Each request becomes `vm.fetch(url, { method, headers, body })` — HTTP into
   the guest's server over unkernel's vsock — and the `Response` is read back as
   bytes. The request body goes in as an `ArrayBuffer`, the response body comes
   out as a `Uint8Array` (no base64).
5. V8 has no event loop, so nano drives one itself (fire timers +
   `pump_message_loop` + microtask checkpoint) until the SDK's async
   `createKernel` / `vm.fetch` / `vm.exited` promises resolve. The isolate is
   `!Send` and lives on its worker thread for the guest's whole life (server
   mode: one resident guest reused across requests).

## Quickstart

For the full runnable walkthrough (nginx container, step by step) see
`examples/wasm-vm/`. In short:

```
scripts/wasm-vm-doctor.sh [unkernel-package-dir]   # check build tools (report-only)
cargo build --bin nano-rs
```

A wasm-vm needs two inputs, both produced at build time (nano needs none of these
tools at run time):

- **Loader bundle** — `scripts/build-wasm-vm-bundle.sh <unkernel-package-dir>
  unkernel.bundle.fetch.js` flattens unkernel's loader (`dist/web.mjs`) into one
  IIFE with a pinned esbuild. The canonical entry is `scripts/wasm-vm-bundle-entry.mjs`.
- **Kernel wasm** — a release asset. The release ships three builds:
  `unkernel-up.wasm` (uniprocessor, ~11 MB), `unkernel-smp.wasm` (~12 MB), and the
  default `unkernel.wasm`. nano pumps one event loop per guest, so use the `up`
  build.
- **Distro image** (optional) — see below.

## Distro images

Without a distro the guest is the base busybox shell. With one it boots a real
userland (Alpine with `apk`, Debian with `apt`, nginx, …). A distro is an erofs
labelled `kwroot` (block size 4096) with an arm64 user space, `/sbin/init` →
busybox, and the kw `/etc/inittab`. `build-distro-erofs.sh` adds the init glue to
an OCI image.

`wasm_vm.distro` is either a **local erofs path** or an **`http(s)://` URL**. For a
URL, nano downloads the erofs once at startup (held in memory, bounded 2 GiB,
5-minute timeout) and boots it — so you can serve your own erofs from static
hosting or S3 and point many deployments at one URL. The URL is trusted operator
config (same tier as a local path); nano does not allowlist hosts, so if app
configs come from untrusted parties, allowlist distro hosts upstream. (The fetch
is host-side: the wasm-vm isolate has no outbound network.)

Prebuilt (curl, checksum-verified against the release's `distros.json`):

```
scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> alpine alpine.erofs
scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> debian debian.erofs
```

From your own OCI image (docker + erofs-utils):

```
scripts/build-distro-erofs.sh nginx:alpine nginx nginx.erofs
```

It pulls the `linux/arm64` image, exports its root file system, points
`/sbin/init` at busybox and installs the kw `/etc/inittab` (which starts the
guest agent `kwbox tty serve` and networking — these live in unkernel's base
layer and show through the overlay), adds the `/usr/lib/kw-distro` marker, and
runs `mkfs.erofs -zlz4hc -b 4096 -L kwroot` (lz4 shrinks the in-memory image;
block size must be <= the guest page size). The image must be **arm64** and have
a working `/bin/sh`. The image's own init (s6/systemd/sysvinit) is not used — the
kw init is injected — and a static busybox is injected when the image lacks one,
so both musl (alpine, nginx:alpine, …) and glibc (debian, php, gitea, …)
userspaces boot. A locally-built image works too (the registry pull is tolerated
if it fails). A `FROM scratch` / single-static-binary image (no shell) is
unsupported. The overlay root is read-only, so apps write to `/tmp` (or a tmpfs
the manifest `command` mounts over a path — e.g. WordPress's sqlite dir). The
manifest `command` starts the workload. This boots a userland; it is not a full
container runtime.

## Manifest

```json
{
  "apps": [{
    "hostname": "app.local",
    "entrypoint": "",
    "wasm_vm": {
      "kernel": "/abs/package/dist/unkernel.wasm",
      "bundle": "/abs/unkernel.bundle.fetch.js",
      "distro": "/abs/nginx.erofs",
      "command": "/docker-entrypoint.sh nginx -g 'daemon off;' &",
      "mode": "server",
      "port": 80,
      "idle_timeout_secs": 300,
      "max_lifetime_secs": 3600,
      "max_requests": 10000,
      "console_enabled": true,
      "console_allow_write": true,
      "eager_boot": true,
      "idle_tick_ms": 250,
      "snapshot_path": "/var/lib/nano/app.snap"
    },
    "limits": { "memory_mb": 512, "workers": 1, "timeout_secs": 60 }
  }],
  "server": { "port": 8100, "host": "127.0.0.1" }
}
```

Notes:

- Omit `distro` for the base busybox shell.
- `console_enabled` works with any `workers` count: each worker has its own
  console hub, so an operator attaches to one worker at a time (see Console).
- `console_allow_write` forwards operator keystrokes to the guest's root shell;
  leave it off for watch-only.
- `eager_boot` boots at startup (logs the boot time) instead of on first request.
- `idle_tick_ms` (server mode) pumps the resident guest every N ms even with no
  request or console. Unset or `0` keeps the guest frozen between requests (the
  default, no idle cost). When set it must be at least 100 ms; each tick pumps a
  bounded burst (≤10 ms), so idle CPU stays well under one core per guest.
  Caveat: at this bound the tick advances *runnable* guest work; guest
  timer/`sleep`-driven jobs need far more contiguous pump than the cap allows and
  are not reliably advanced — treat the small-budget tick as "keep warm", not
  "run cron". Raising the budget trades idle CPU for more guest progress.
- `snapshot_path` (server mode) restores the guest from a snapshot file instead of
  cold-booting. When the file is absent, worker 0 warms the guest with an internal
  `GET /` probe (operator traffic, before any client request) and captures a
  baseline snapshot there — so no client/tenant request state is baked into the
  snapshot; later boots restore from it and log `ready in <N> ms (restored)`. The
  temp file is written `0600`, `O_NOFOLLOW`, `create_new`, then renamed. The snapshot is tied to the
  kernel build and distro image — a mismatch (after an upgrade) is rejected, the
  stale file is removed, and the guest cold-boots, capturing a fresh one. The file
  is the guest's memory (tens to hundreds of MiB); needs unkernel >= v0.3.0-261208.
  The win scales with cold-start cost: large for a slow binder (a migrating app),
  negligible for one that binds instantly (nginx).
- `/` inside a distro is a read-only overlay — write to `/tmp`.

Run with `nano-rs run --config app.json`; reach it at the `server.port`
(`curl -H 'Host: app.local' http://127.0.0.1:8100/`). On boot nano logs the image
boot time: `resident wasm-vm image ready in <N> ms (distro)`.

## Console

```
nano-rs worker console app.local                 # read-only, watch output
nano-rs worker console app.local --write --raw   # interactive shell
nano-rs worker console app.local --worker 2       # attach to worker 2 (default 0)
```

- `--worker N` picks the worker to attach to (default `0`); each worker runs its
  own resident guest. List workers and their kind with `GET /admin/ps` (or
  `/admin/isolates` for JSON).
- `--write` forwards your stdin to the guest (needs `console_allow_write`).
- On a TTY, `--write` switches to raw mode: no local echo, immediate keys,
  **Ctrl-C goes to the guest**, and you **detach with Ctrl-]**.
- `--raw` passes guest output through verbatim (colors render). Without it,
  control bytes are stripped to defeat terminal-escape injection from an
  untrusted guest.
- Run the daemon and the console in **separate terminals**: Ctrl-C in the daemon
  terminal stops nano; Ctrl-] in the console terminal just detaches.

The control socket is a `0600` Unix socket in a private per-uid `0700` dir,
authorized by peer uid (same user only). Override its path with
`NANO_CONTROL_SOCK` on both the daemon and the console client.

## Licensing & dependencies

nano vendors no unkernel code or artifacts. The repository contains no kernel
wasm, no distro erofs, no loader bundle, and no unkernel source; there is no
Cargo dependency on unkernel. The `wasm-vm` code references unkernel only as an
API contract (`createKernel`, the `BlockDevice` interface, `vm.fetch`/`write`/
`onOutput`/`exited`, the `kwroot` erofs layout) in the boot scripts.

unkernel is licensed `MIT AND GPL-2.0-only`: the JS SDK (source of the loader
bundle) is MIT; the kernel wasm is GPL-2.0 (Linux). GPL-2.0 obligations attach on
conveying (distribution), not on running. The operator supplies the kernel wasm
and distro images at build/run time from their own copy of the unkernel package;
nano does not redistribute them.

Operational notes:

- Do not commit kernel wasm, distro erofs, or loader bundles into a nano
  repository. Treat them as externally-supplied build inputs.
- Pin the unkernel version in use; the release tag (`v<package-version>`) ties
  the kernel wasm, loader bundle, and distro images together.
- `fetch-wasm-vm-distro.sh` downloads from `github.com/pithings/unkernel`
  releases — an availability dependency on that repo.
- Distributing a kernel wasm invokes GPL-2.0 (source-offer). The
  aggregation-vs-derivative question for a loader over a stable API is a legal
  determination, out of scope for this document.

## Limitations

- Request and response bodies are buffered, not streamed (nano's HTTP model is
  buffered end to end). No trailers.
- The console attaches to one worker at a time; with `workers > 1`, pick it with
  `--worker N` (each worker runs its own resident guest).
- The kernel wasm and distro image are held in memory; size `limits.memory_mb`
  accordingly (an nginx:alpine distro is ~60 MB).
- Not a container runtime: no image layers at run time, no orchestration. The
  manifest `command` runs the image's entrypoint/cmd and boots a userland.
- Images must be arm64 and have a working `/bin/sh`. The kw init is injected, so
  the image's own init is irrelevant; musl (alpine) and glibc (debian) both boot.
  `FROM scratch` / single-static-binary images (no shell) are not supported.

## Troubleshooting

- **`console socket path … too long`** — `NANO_CONTROL_SOCK` (or the default dir)
  exceeds the Unix `sun_path` limit (~100 chars). Set it to a short path.
- **`… not owned by the current user`** — the socket or its dir is owned by
  another uid; the console refuses it. Remove the stale dir or fix ownership.
- **Can't type into the console** — pass `--write`, and the wasm-vm app must have
  `console_allow_write: true`. Press Enter in cooked (non-`--write`) mode.
- **Garbled escapes like `[33m`** — the output sanitizer stripped ESC; use
  `--raw` for a trusted guest to see colors.
- **Ctrl-C killed the daemon** — you pressed it in the daemon terminal. Use a
  separate terminal for the console and detach with Ctrl-].
- **`mkfs.erofs not found` / `docker … not reachable`** — run `wasm-vm-doctor.sh`;
  install the named tool. These are only for building a distro, not for nano.
