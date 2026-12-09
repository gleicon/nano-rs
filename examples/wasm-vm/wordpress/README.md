# WordPress on SQLite in a wasm-vm worker

Runs WordPress (php-cli + the official `sqlite-database-integration` drop-in) as a
single arm64 image — one process, SQLite file, no MySQL and no second container.
`../wordpress.json` is the manifest.

Verified on unkernel v0.3.0-261208 (`unkernel-up.wasm`): the installer serves at
`/wp-admin/install.php` (HTTP 200, `<title>WordPress › Installation</title>`),
SQLite-backed.

## Build

```
# 1. Build the image (arm64).
docker build --load --platform linux/arm64 -t wp-sqlite:arm64 .

# 2. Turn it into a distro erofs (injects a static busybox for the glibc image,
#    lz4-compresses: ~676 MB tree -> ~326 MB erofs).
../../../scripts/build-distro-erofs.sh wp-sqlite:arm64 wpsqlite ./wpsqlite.erofs

# 3. Get the kernel + loader bundle (see ../README.md). Use unkernel-up.wasm.
```

## Run

Edit `../wordpress.json`: replace the three `REPLACE/` paths with the absolute
paths to `unkernel-up.wasm`, the loader bundle, and `wpsqlite.erofs`. Then:

```
nano-rs run --config examples/wasm-vm/wordpress.json
curl -H 'Host: wp.local' http://127.0.0.1:8102/wp-admin/install.php
# <title>WordPress &rsaquo; Installation</title>
```

`/` (`http://127.0.0.1:8102/`) 302-redirects to the installer; curl the
`/wp-admin/install.php` path directly (WP builds the redirect as an absolute
`http://wp.local/...` URL that bypasses the proxy).

## How it works (the non-obvious parts)

The overlay root is read-only (writes only land in `/tmp`), and WordPress + the
SQLite driver have three requirements the image and manifest satisfy:

- **SQLite DB in `/tmp`** — `wp-config.php` sets `DB_DIR=/tmp/wpdb/`; the manifest
  `command` creates it and mounts a tmpfs over `wp-content/database`.
- **`mysqli` extension present** — `wpdb` calls `mysqli_*` symbols in its error
  paths even on the SQLite driver, so the image installs `mysqli` alongside
  `pdo_sqlite`.
- **Standard `DB_*` constants defined** — the SQLite driver still requires
  `DB_NAME` et al. (it emulates MySQL's `information_schema`); the values are
  unused. Omitting them yields "The database name was not set".

SQLite data in `/tmp` is ephemeral (tmpfs) — it resets when the guest is reaped or
restarted. This is a demo of running the stack, not a persistent install.
