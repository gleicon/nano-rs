# Outbound access and the app vault

One section per app decides what its code can reach. It works the same for JS
workers and wasm-vm guests.

```json
{
  "hostname": "agent.example.com",
  "entrypoint": "./agent.js",
  "outbound": {
    "allow": ["registry.npmjs.org", "db.example.com:5432"],
    "vault": "/etc/nano/vaults/agent.json"
  }
}
```

## `allow`

| Entry | Meaning |
|---|---|
| `api.example.com` | that name, HTTPS only (port 443) |
| `db.example.com:5432` | that name and port |
| `10.0.3.4:5432` | that address; the only way to reach a private one |
| `udp://ntp.example.com:123` | UDP, wasm-vm only |
| `*` | any public host, any TCP port |

There are no sub-domain wildcards, path rules or DNS rules. A public name that
resolves to an internal address is refused, and link-local (cloud metadata) is
refused even when listed. Every redirect is checked again.

Without an `outbound` section a JS app can reach any public host. That is the 2.x
default and logs a warning; 3.0 will deny. A wasm-vm app without one has no
network. `wasm_vm.network` still works until 3.0 and cannot be combined with
`outbound`.

## `vault`

An app has one vault: a file with every secret it owns. The config only says where
it is.

```json
{
  "app": "agent.example.com",
  "secrets": {
    "GITHUB_TOKEN": { "host": "api.github.com", "value": "ghp_..." },
    "STRIPE_KEY": { "host": "api.stripe.com", "value": "sk_live_..." }
  }
}
```

- `app` must be the app's hostname. nano refuses to open a vault for any other app.
- `host` is the one host the secret may go to, and is allowed automatically.
- The file must not be accessible to other users (`chmod 600`), and must be outside
  the app's `vfs_disk` directory. In Kubernetes, set `defaultMode: 0400`.
- If the vault cannot be opened, the app runs with no outbound access.

The file holds plain values, so protect it like a private key. Any tool that can
render a file (Vault Agent, SOPS, systemd credentials) can produce it.

Tenant code sees a random placeholder under the secret's name and uses it as if it
were the token:

```js
await fetch("https://api.github.com/user", {
  headers: { Authorization: `Bearer ${Nano.env.GITHUB_TOKEN}` },
});
```

While sending, nano replaces the placeholder with the real value. Only in request
headers (HTTP Basic included), only over HTTPS, only to that host. A placeholder
in a URL, a body, or a request to any other host stops the request and logs
`secret misuse blocked`: nothing legitimate does that.

If the host echoes the value, the response is scrubbed before tenant code sees it.
A redirect to another origin drops `Authorization`, `Cookie` and any header with a
placeholder.

### wasm-vm guests

nano cannot see inside a guest's TLS. A guest calls the bound host over plain HTTP
and nano makes the HTTPS call. The secret's name is an environment variable of
`wasm_vm.command`:

```sh
curl -H "Authorization: Bearer $GITHUB_TOKEN" http://api.github.com/user
```

The plain HTTP part never leaves the nano process. HTTPS from the guest to the
same host also works, but carries the placeholder as it is. A vault cannot be
combined with `wasm_vm.snapshot_path`, because placeholders change on every start.

## What this does not do

- It does not stop an app from sending data to a host you allowed.
- Scrubbing finds the value and its Basic form. A host that returns it encoded in
  another way can still reveal it.
- Most values that must be used inside the isolate still belong in `env_vars`, where
  tenant code can read them. The one exception is the `nano:gas` Google
  service-account key (`GOOGLE_SERVICE_ACCOUNT_KEY`): nano holds it host-side, strips
  it from `Nano.env`, and signs the OAuth assertion itself, so tenant code cannot
  read it (set it in `env_vars` as before; it is moved out automatically).
- `env_vars` and `outbound` are read when an app's workers start.

## Planned

See [SANDBOX.md](SANDBOX.md) for the full roadmap. Two items touch this component:

- **Resilience controls (2.18).** Per-request deadline and timeout, a per-host
  circuit breaker, a retry budget, and bulkhead/backpressure, following Tiger Style
  limits and the Finagle / *Release It!* patterns. These live in the `outbound`
  module so every tenant's traffic goes through one governed path.
- **Modular vault (2.18).** The file vault becomes one backend behind a trait, so a
  remote vault (HashiCorp Vault, a cloud secret manager) can be added without
  changing callers. The `vault` key will accept a tagged backend as well as today's
  path, so existing config keeps working.
