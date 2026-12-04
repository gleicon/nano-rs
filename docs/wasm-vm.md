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

## 1. Check your tools

```
scripts/wasm-vm-doctor.sh [unkernel-package-dir]
```

Report-only (never installs). It checks node/npx (loader bundle), docker or sdme plus `mkfs.erofs` (build a distro from an OCI image), and curl (download a prebuilt distro), and prints the exact install command for anything missing. None of these are needed to build or run nano itself.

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
userland (Alpine with `apk`, Debian, …). A distro is an erofs labelled `kwroot`
with an arm64 user space, `/bin/sh`, `/sbin/init`, and `/usr/lib/kw-distro`.

Prebuilt (curl, checksum-verified against the release index):

```
scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> alpine alpine.erofs
```

From your own OCI image (docker or sdme, plus erofs-utils):

```
scripts/build-distro-erofs.sh alpine:3.20 alpinedocker app.erofs
```

Without docker, the script pulls and exports the image with [sdme](https://github.com/fiorix/sdme) instead; `DISTRO_RUNTIME=docker|sdme` picks one explicitly. sdme runs on Linux as root and pulls for the host architecture, so use an arm64 host, such as an aarch64 Lima VM on Apple Silicon:

```
sudo DISTRO_RUNTIME=sdme scripts/build-distro-erofs.sh alpine:3.20 alpine app.erofs
```

It exports the image's root file system, injects a pid1 (`/sbin/init`) that runs unkernel's base setup (`/usr/lib/kw/rc`, `/usr/lib/kw/net`), keeps `kwbox tty serve` running, runs the image's OCI entrypoint/cmd and keeps a console shell, adds the `kw-distro` marker, and runs `mkfs.erofs -L kwroot`. The image must be **arm64** and have `/bin/sh` (true for ~all Docker Hub / GHCR base images); a `FROM scratch` single-binary image has no shell and is unsupported. The image's own cmd runs under the injected init, and the tab's `command` can also drive the console. This boots a userland; it is not a container runtime.

## 4. The manifest

```json
{
  "apps": [{
    "hostname": "app.local",
    "entrypoint": "",
    "wasm_vm": {
      "kernel": "/abs/unkernel.wasm",
      "bundle": "/abs/unkernel.bundle.fetch.js",
      "distro": "/abs/app.erofs",
      "command": "echo UP; BODY='hello'; while true; do printf \"HTTP/1.1 200 OK\\r\\nContent-Length: ${#BODY}\\r\\nConnection: close\\r\\n\\r\\n$BODY\" | nc -l -p 8080; done &",
      "mode": "server",
      "port": 8080,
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
resident tab image ready in 414 ms (distro)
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
  accordingly (a Debian distro is ~78 MB).
- Not a container runtime: no image layers at run time, no orchestration. The
  injected pid1 runs the image's entrypoint/cmd and boots a userland.
- `FROM scratch` / single-static-binary images (no `/bin/sh`) are not supported.
- Images are arm64 (the unkernel kernel is arm64); build distro images from arm64
  image variants.

## Troubleshooting

- **`console socket path … too long`** — `NANO_CONTROL_SOCK` (or the default dir)
  exceeds the Unix `sun_path` limit (~100 chars). Set it to a short path.
- **`… not owned by the current user`** — the socket or its dir is owned by
  another uid; the console refuses it. Remove the stale dir or fix ownership.
- **Can't type into the console** — pass `--write`, and the tab must have
  `console_allow_write: true`. Press Enter in cooked (non-`--write`) mode.
- **Garbled escapes like `[33m`** — the output sanitizer stripped ESC; use
  `--raw` for a trusted guest to see colors.
- **Ctrl-C killed the daemon** — you pressed it in the daemon terminal. Use a
  separate terminal for the console and detach with Ctrl-].
- **`mkfs.erofs not found` / `docker … not reachable`** — run `wasm-vm-doctor.sh`;
  install the named tool. These are only for building a distro, not for nano.
