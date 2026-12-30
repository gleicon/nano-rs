# nano sandbox: design and roadmap

nano keeps many tenants as isolates in one process. That holds for tenants who are
strangers but not attackers; for hostile ones, the roadmap below adds a lockdown
around the process and an opt-in separate process. The bugs that made sharing
unsafe are fixed as of 2.17.0, and secrets no longer enter the isolate.

## Why isolates stay

An extra isolate costs about 1.5 MB. A process serving a single tenant starts at
about 17 MB of private memory, so a process per tenant would cost roughly ten times
more.

| Tenants, one isolate each | Private memory | Average time to first response |
| --- | --- | --- |
| 1 | 17 MB | 4.3 ms |
| 50 | 89 MB | 2.7 ms |
| 200 | 307 MB | 2.4 ms |

Measured on a two-core Linux machine, release build, with a one-line handler. Real
apps will use more.

## The design

![Isolates share one process; the secret is added after the request leaves them](images/sandbox-outbound.png)

Every tenant — JS isolate or wasm-vm Linux guest — reaches the network through one
path, `outbound`:

1. Is this host and port on the allow list? Asked again on every redirect.
2. Swap placeholder for the real secret: headers only, HTTPS only, its one host
   only.
3. Scrub the secret from the answer.

A tenant holds a placeholder, never the secret. See [OUTBOUND.md](OUTBOUND.md).

## How far isolates go

| Threat | Isolates today (2.17) | With the lockdown (2.18) | Still needs its own process or VM |
| --- | --- | --- | --- |
| Tenant loops or fills memory | Contained: 503, isolate recycled | Same | No |
| Tenant leaks its own API secret | Blocked: it only has a placeholder | Same | No |
| Tenant reaches internal services | Blocked on every hop | Same | No |
| Bug in nano's own native code | No known way in; two `unsafe` blocks left | Also confined by seccomp and Landlock | No |
| Bug in V8 itself | Reaches every tenant in the process | Harder: confined by the lockdown | Yes, for hostile tenants |
| Timing attacks between tenants | Not addressed | Not addressed | Yes |

The last two rows are the ceiling. V8 bugs are found and exploited regularly, and
no setting removes that risk while tenants share an address space. This is an
accepted, documented limitation, not a bug: apps that need more get a process of
their own by configuration (3.0), and everyone else keeps the cheap path. The
lockdown (2.18) confines a V8 escape to a process that cannot open a file or start
a program, which is the practical mitigation for strangers-not-attackers.

## What was fixed in 2.17.0

Reviewing the `unsafe` code found bugs worse than the first review did. `unsafe`
went from about 60 uses to two, both in callbacks V8 makes into nano; the compiler
now rejects new ones (`#![deny(unsafe_code)]`). See the 2.17.0 section of
[../CHANGELOG.md](../CHANGELOG.md) for the full list.

## Roadmap

1. **2.17 — ship the fixes, `outbound` and the credential swap.** Done. Nothing
   changes for apps without an `outbound` section beyond the behaviour changes in
   the changelog.
2. **2.18 — lock the process and harden outbound.**
   - Seccomp and Landlock applied at startup, after config and images are loaded.
     Done when a build with a deliberate native-code hole cannot open a file or
     start a program.
   - **Outbound resilience controls** in the `outbound` module (Tiger Style limits,
     Finagle / *Release It!* patterns): per-request deadline and timeout, circuit
     breaker per host, retry budget, and bulkhead/backpressure so one slow host
     cannot starve a worker. Kept in `src/outbound` for now; promoted to its own
     crate only if another binary needs it.
   - **Modular vault.** Make the vault a backend trait so a file vault is one
     implementation and a remote one (HashiCorp Vault, cloud secret managers) can
     be added without touching callers. The config key moves from a bare path to a
     tagged backend (`{ "file": "…" }`) while still accepting the 2.17 path form,
     so no existing config breaks.
3. **V8 sandbox — measure, do not commit.** No prebuilt V8 152.2 ships with the
   sandbox, so adopting it means building V8 from source in CI, and it forces
   pointer compression that may cap total heap across isolates. The hostile-tenant
   gap is better closed by the 2.18 lockdown plus 3.0 process isolation. Revisit
   only if a prebuilt sandboxed library appears or the measured cost is acceptable;
   not a milestone.
4. **3.0 — deny by default.** `outbound` becomes required for network access,
   `wasm_vm.network` goes away, and `"isolation": "process"` becomes available per
   app for tenants that must not share an address space.

One cheap win on the way: each worker starts its own async runtime (three threads
per isolate on two cores, growing with core count). A shared runtime would remove
most of them.

## Parked

Everything taken from remo — content-hashed deploys, policy in the same commit,
owner approval of wider access — is parked until after 3.0.

## Known gaps

- Slow native calls ignore the CPU limit: a huge RSA key holds that tenant's own
  worker. (PBKDF2 is bounded as of 2.17.1; a general budget tied to the live CPU
  limit is a 2.18 refinement.)

Closed since this doc was first written:

- **The `nano:gas` service-account key is no longer readable by the app** (2.17.2).
  nano holds the key host-side and signs the OAuth assertion in Rust; it is stripped
  from `Nano.env`.
- **The admin API now applies `env_vars`, `limits` and `outbound`** (2.17.2). It and
  the data plane share one live registry; create/update/delete take effect on the
  next request (an updated warm pool is rebuilt via a per-host config version).

## Sources

- [Everyone Is Sandboxing Agents Backwards](https://contra.io/blog/agent-sandboxing-network-first/), Eric Schoffstall, 23 December 2026
- [When agentic glue melts](https://research.checkpoint.com/2026/when-agentic-glue-melts/), Check Point Research, 2026
- Michael T. Nygard, *Release It!* (stability patterns: circuit breaker, bulkhead, timeouts)
- [Finagle](https://twitter.github.io/finagle/) — client-side resilience as a composable stack
