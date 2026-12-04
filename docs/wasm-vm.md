# wasm-vm worker: running a Linux container in nano

The **wasm-vm** worker boots an unkernel (Linux-in-WASM) guest inside a nano V8
isolate and serves it over HTTP. Build with the `wasm-vm` cargo feature.

Design: `docs/unkernel-worker-feasibility.md`. Status: `docs/wasm-vm-next-steps.md`.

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

## 1. Check your tools

```
scripts/wasm-vm-doctor.sh [unkernel-package-dir]
```

Report-only (never installs). It checks node/npx (loader bundle), docker +
`mkfs.erofs` (build a distro from an OCI image), and curl (download a prebuilt
distro), and prints the exact install command for anything missing. None of
these are needed to build or run nano itself.

Build the binary once:

```
cargo build --features wasm-vm --bin nano-rs
```

## 2. The loader bundle (one-time)

nano runs unkernel's loader as a classic script, so its ESM must be flattened to
one IIFE. `build-wasm-vm-bundle.sh` does that with a pinned esbuild from an unpacked
unkernel npm package (which carries `dist/unkernel.wasm` and `dist/web.mjs`):

```
scripts/build-wasm-vm-bundle.sh <unkernel-package-dir> unkernel.bundle.fetch.js
```

The entry it bundles is `scripts/wasm-vm-bundle-entry.mjs` (the canonical source —
edit it there). The kernel wasm you point the manifest at is the package's
`dist/unkernel.wasm`.

## 3. A distro image (optional, for a real container)

Without a distro the guest is the base busybox shell. With one it boots a real
userland (Alpine with `apk`, nginx, …). A distro is an erofs labelled `kwroot`
(block size 4096) with an arm64 busybox user space, `/sbin/init` → busybox, and
the kw `/etc/inittab`. `build-distro-erofs.sh` adds the init glue to an OCI image.

Prebuilt (curl, checksum-verified against the release index):

```
scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> alpine alpine.erofs
```

From your own OCI image (docker + erofs-utils):

```
scripts/build-distro-erofs.sh nginx:alpine nginx nginx.erofs
```

It pulls the `linux/arm64` image, exports its root file system, points
`/sbin/init` at busybox and installs the kw `/etc/inittab` (which starts the
guest agent `kwbox tty serve` and networking — these live in unkernel's base
layer and show through the overlay), adds the `/usr/lib/kw-distro` marker, and
runs `mkfs.erofs -b 4096 -L kwroot` (block size must be <= the guest page size).
The image must be **arm64** and **busybox/alpine-based** (its init reads
`/etc/inittab`): alpine, nginx:alpine, python:alpine, node:alpine, redis:alpine,
… A `FROM scratch` or non-busybox (systemd/sysvinit) image is unsupported. The
manifest `command` starts the workload. This boots a userland; it is not a full
container runtime.

## 4. The manifest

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
      "eager_boot": true
    },
    "limits": { "memory_mb": 512, "workers": 1, "timeout_secs": 60 }
  }],
  "server": { "port": 8100, "host": "127.0.0.1" }
}
```

Notes:

- Omit `distro` for the base busybox shell.
- `console_enabled` requires `workers: 1` (the console fans in/out per pool, so
  >1 worker would interleave guests ambiguously — validation rejects it).
- `console_allow_write` forwards operator keystrokes to the guest's root shell;
  leave it off for watch-only.
- `eager_boot` boots at startup (logs the boot time) instead of on first request.
- `/` inside a distro is a read-only overlay — write to `/tmp`.

## 5. Run and reach it

```
nano-rs run --config app.json                       # boots eagerly; logs boot time
curl -H 'Host: app.local' http://127.0.0.1:8100/    # -> hello
```

On boot nano logs the total image boot time, for monitoring/benchmarking:

```
resident wasm-vm image ready in 414 ms (distro)
```

## 6. Attach the console

```
nano-rs worker console app.local                 # read-only, watch output
nano-rs worker console app.local --write --raw   # interactive shell
```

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
- The console requires `limits.workers = 1`.
- The kernel wasm and distro image are held in memory; size `limits.memory_mb`
  accordingly (an nginx:alpine distro is ~60 MB).
- Not a container runtime: no image layers at run time, no orchestration. The
  manifest `command` runs the image's entrypoint/cmd and boots a userland.
- Images must be arm64 and busybox/alpine-based (the distro init reads
  `/etc/inittab`). `FROM scratch` and non-busybox (systemd/sysvinit) images are
  not supported.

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
