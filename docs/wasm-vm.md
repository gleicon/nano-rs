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

A wasm-vm worker (`src/worker/wasm_vm/`) runs unkernel's JS loader in a heap-capped
V8 isolate: it loads the bundle (which defines `globalThis.createKernel`), injects
the kernel wasm and distro erofs as `ArrayBuffer`s, and calls
`createKernel({ kernel, distro })`. V8 has no event loop, so nano drives one (fire
timers + `pump_message_loop` + microtask checkpoint) until the SDK's promises
resolve. Each request is one `vm.fetch` into the guest's server over vsock. The
isolate is `!Send` and lives on its worker thread for the guest's life.

Full walkthrough (globals, boot script, body handling): `docs/wasm-vm-architecture.md`.

## Quickstart

For the full runnable walkthrough (nginx container, step by step) see
`examples/wasm-vm/`. In short:

```
scripts/wasm-vm-doctor.sh [unkernel-package-dir]   # check build tools (report-only)
cargo build --bin nano-rs
```

A wasm-vm needs two inputs, both produced at build time:

- **Loader bundle** — `scripts/build-wasm-vm-bundle.sh <unkernel-package-dir>
  unkernel.bundle.fetch.js` flattens unkernel's loader (`dist/web.mjs`) into one
  IIFE with a pinned esbuild. The canonical entry is `scripts/wasm-vm-bundle-entry.mjs`.
- **Kernel wasm** — a release asset. The release ships three builds:
  `unkernel-up.wasm` (uniprocessor, ~11 MB), `unkernel-smp.wasm` (~12 MB), and the
  default `unkernel.wasm`. nano pumps one event loop per guest, so use the `up`
  build.
- **Distro image** (optional) — see [Choosing an image source](#choosing-an-image-source).

### Run the examples (manual test)

`scripts/wasm-vm-examples-test.sh` boots each `examples/wasm-vm` manifest against
artifacts you point it at and checks it serves — the quickest way to confirm a
working setup. It is non-destructive (temp manifests in a private dir, one
background nano process per case, nothing deleted outside its temp dir).

```
# what's present (dir holds unkernel-up.wasm, the bundle, and *.erofs distros):
scripts/wasm-vm-examples-test.sh check --art /path/to/artifacts

# run all runnable examples (missing distros are skipped, not failed):
scripts/wasm-vm-examples-test.sh run --art /path/to/artifacts

# a public image over unoci (no local distro), one example:
scripts/wasm-vm-examples-test.sh run alpine-url --art /path/to/artifacts \
  --distro-url https://unoci.dev/v0/docker.io/library/alpine:3.20
```

## Choosing an image source

Three ways to get the rootfs the guest boots. Pick by what you have:

| You have / want | Route | Needs locally | `wasm_vm.distro` value |
|---|---|---|---|
| A public image from Docker Hub / GHCR, no tooling | unoci URL | nothing (internet at startup) | `https://unoci.dev/v0/docker.io/library/<img>:<tag>` |
| A prebuilt unkernel distro (alpine, debian) | fetch script | `curl` | a local `*.erofs` path |
| Your own / custom / offline image | build locally | `docker` + `erofs-utils` | a local `*.erofs` path |

All three end at a `kwroot` erofs: unoci and `build-distro-erofs.sh` run the same
conversion (rootfs → erofs + kw init/busybox injection) — unoci server-side, the
script locally. Images must be **arm64** with a working `/bin/sh`. The kernel wasm
and loader bundle are always supplied locally (see Quickstart); only the distro has
these three sources.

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

### A public OCI image from the internet (unoci)

[unoci](https://unoci.dev) converts a public `linux/arm64` OCI image (Docker Hub,
GHCR) into a bootable `kwroot` erofs served at a URL — the same conversion
`build-distro-erofs.sh` does, but server-side, so you need no local docker or
erofs-utils. Point `wasm_vm.distro` at it:

```
"distro": "https://unoci.dev/v0/docker.io/library/alpine:3.20"
```

nano downloads that erofs host-side at startup (eager, not lazy range-read) and
boots it. Verified: `alpine:3.20` boots and `cat /etc/os-release` returns `Alpine
Linux` (aarch64). Caveats — a runtime dependency on unoci.dev and trust in its
conversion for an untrusted guest: pin an immutable tag or `@sha256` digest in
production; for a private image push a public arm64 image to GHCR and allowlist it
on unoci, or self-host. Use `build-distro-erofs.sh` for offline/private/custom.

### A prebuilt unkernel distro

Prebuilt (curl, checksum-verified against the release's `distros.json`):

```
scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> alpine alpine.erofs
scripts/fetch-wasm-vm-distro.sh <unkernel-package-dir> debian debian.erofs
```

### Build from your own OCI image (docker + erofs-utils)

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
      "kernel": "/abs/unkernel-up.wasm",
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
      "snapshot_path": "/var/lib/nano/app.snap",
      "network": {
        "presets": ["dns", "https"],
        "egress": [{ "proto": "tcp", "to": "10.1.2.3/32", "ports": [5432] }]
      }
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
  temp file is written `0600`, `O_NOFOLLOW`, `create_new`, then renamed.
  The snapshot is tied to the kernel build and distro image — a mismatch (after an
  upgrade) is rejected, the stale file is removed, and the guest cold-boots,
  capturing a fresh one. The file is the guest's memory (tens to hundreds of MiB);
  needs unkernel >= v0.3.0-261208.
  The win scales with cold-start cost: large for a slow binder (a migrating app),
  negligible for one that binds instantly (nginx).
- `network` opens guest egress; absent = **deny-all** (no outbound). See Networking.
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

## Networking

The guest has **no outbound network** unless the manifest's `wasm_vm.network`
opens it — deny-by-default, modeled on cloud security groups. nano runs the
guest's TCP and UDP flows and DNS lookups on real host sockets (no Wisp, no proxy);
the policy is enforced host-side, so the guest cannot bypass it.

```json
"network": {
  "presets": ["dns", "https"],
  "egress": [
    { "proto": "tcp", "to": "0.0.0.0/0", "ports": [80, 443] },
    { "proto": "tcp", "to": "api.example.com", "ports": [443] },
    { "proto": "tcp", "to": "10.1.2.3/32", "ports": [5432] },
    { "proto": "udp", "to": "8.8.8.8/32", "ports": [53] }
  ],
  "allow_private": false,
  "allow_all": false
}
```

- **Deny-all by default.** No `network` (or empty rules) = no egress. A connection
  is allowed only if a rule matches its resolved IPv4 + port + proto.
- **`egress`** rules: `{ proto: "tcp"|"udp", to: "<CIDR or hostname>", ports: [..] }`.
  Empty `ports` = any port.
- **`to`** is an IPv4 CIDR (`0.0.0.0/0`, a bare `1.2.3.4`) **or** a hostname
  (`api.example.com`). A hostname rule admits exactly the IPs that name resolves to
  at `lookup` time — not a raw IP the guest dialed without resolving the name, and
  not another name that happens to share an address. Hostname rules imply DNS.
- **`presets`** expand to standard rules: `dns`, `http`, `https`, `web` (80+443),
  `postgres`, `mysql`, `redis`, `smtp`, `ntp`.
- **`allow_private: false`** is a hard floor: loopback, RFC1918/CGNAT private,
  link-local and the cloud-metadata address (`169.254.169.254`) are refused even
  under a `0.0.0.0/0` rule or `allow_all`, unless set to `true` (dangerous — only
  for a trusted guest that must reach internal hosts).
- **`allow_all: true`** permits every destination and port (still subject to the
  floor). The trusted single-tenant escape hatch.

A refused connection reaches the guest as a connection reset (UDP: ICMP
port-unreachable); a name that does not resolve, as a DNS failure. TCP applies flow
control both ways — a per-connection `buffered` count throttles the guest's writes
(hard-capped), and host->guest reads block on a bounded queue. Covers `apk`/`apt`,
`git`, HTTPS APIs, TCP database clients, and UDP (DNS/NTP/QUIC). Not carried: ICMP
(`ping` needs a raw socket) and SNI/Host deep-sniff rules.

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
- Guest networking is deny-all until `network` opens it. It carries TCP + UDP
  egress and DNS, with CIDR and hostname rules. No ICMP (`ping`); no SNI/Host
  deep-sniff rules (hostname rules match resolved IPs, not the TLS/HTTP name).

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
