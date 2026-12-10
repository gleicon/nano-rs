//! Tab (Linux-in-WASM) app manifest: parsing, validation, and image loading.
//!
//! Split out of the main config module so the wasm-vm declarative spec lives in
//! one place.

use super::ValidationErrors;
use serde::{Deserialize, Serialize};

/// Declarative image spec for a tab (Linux-in-WASM) app.
///
/// A tab app sets `tab` instead of `entrypoint`/`sliver`. `kernel` and `bundle`
/// are on-disk paths to the unkernel module and its loader bundle (which must
/// define `createKernel`); `command` is what the booted guest runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WasmVmManifest {
    /// Path to the unkernel kernel wasm module.
    pub kernel: String,
    /// Path to the loader bundle (defines `globalThis.createKernel`).
    pub bundle: String,
    /// Optional path to a distro image (OCI/container rootfs as erofs). When set,
    /// the guest boots this read-only under an overlay and runs its init instead
    /// of the base shell. Relative paths resolve against the manifest base.
    #[serde(default)]
    pub distro: Option<String>,
    /// Command the booted guest runs. In `exec` mode it runs then powers off; in
    /// `server` mode it starts the guest's HTTP server and the guest stays resident.
    pub command: String,
    /// Execution model: `exec` (boot-per-request, default) or `server` (resident).
    #[serde(default)]
    pub mode: crate::worker::WasmVmMode,
    /// Guest HTTP server port reached by `vm.fetch` in `server` mode.
    #[serde(default = "default_wasm_vm_port")]
    pub port: u16,
    /// Resident guest idle ceiling in seconds (`server` mode). Unset uses the default.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    /// Resident guest absolute age ceiling in seconds (`server` mode).
    #[serde(default)]
    pub max_lifetime_secs: Option<u64>,
    /// Resident guest request ceiling (`server` mode).
    #[serde(default)]
    pub max_requests: Option<u64>,
    /// Allow a read-only operator console attach (`server` mode). Default off.
    #[serde(default)]
    pub console_enabled: bool,
    /// Also forward operator console input to the guest stdin (`vm.write`).
    /// Root-equivalent; default off even with `console_enabled`.
    #[serde(default)]
    pub console_allow_write: bool,
    /// Boot the resident guest at startup instead of on first request (`server`).
    #[serde(default)]
    pub eager_boot: bool,
    /// Pump the resident guest every N ms even with no request or console
    /// (`server` mode). Unset/`0` keeps the guest frozen between requests (the
    /// default, no idle cost). When set it must be at least
    /// `WASM_VM_IDLE_TICK_MS_MIN`; each tick pumps a bounded burst, so idle CPU is
    /// capped well below one core. At that bound it advances *runnable* guest work
    /// but not reliably guest timer/`sleep`-driven jobs (they need more contiguous
    /// pump than the cap allows) — a "keep warm", not a cron scheduler.
    #[serde(default)]
    pub idle_tick_ms: Option<u64>,
    /// Snapshot file for restore-on-boot (`server` mode). When set and the file
    /// exists, the guest restores from it (skipping cold start); when set and the
    /// file is absent, worker 0 captures a snapshot after the first served request
    /// and writes it here, so later boots restore. A snapshot is tied to the kernel
    /// build and distro image — on a mismatch the restore is rejected, the stale
    /// file is removed, and the guest cold-boots (self-healing across upgrades).
    #[serde(default)]
    pub snapshot_path: Option<String>,
    /// Guest egress policy (the "security group"). Absent = deny-all: the guest has
    /// no outbound network. See [`NetworkConfig`].
    #[serde(default)]
    pub network: Option<NetworkConfig>,
}

/// Egress policy for a wasm-vm guest, modeled on cloud security groups:
/// deny-by-default, allow-only rules, with a hard floor on private/metadata
/// addresses. Compiled to a `NetPolicy` enforced host-side.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    /// Allow rules; a destination is permitted if any matches.
    #[serde(default)]
    pub egress: Vec<EgressRule>,
    /// Named presets expanding to standard rules: `dns`, `http`, `https`, `web`,
    /// `postgres`, `mysql`, `redis`, `smtp`, `ntp`.
    #[serde(default)]
    pub presets: Vec<String>,
    /// Drop the private/loopback/link-local/metadata floor (opt-in; dangerous).
    #[serde(default)]
    pub allow_private: bool,
    /// Allow all destinations and ports (still subject to the floor unless
    /// `allow_private`). Trusted single-tenant escape hatch.
    #[serde(default)]
    pub allow_all: bool,
}

/// One egress allow rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EgressRule {
    /// `tcp` or `udp`.
    pub proto: String,
    /// Destination: an IPv4 CIDR (`0.0.0.0/0`, `10.1.2.3/32`, a bare `1.2.3.4`) or
    /// a hostname (`api.example.com`), resolved at lookup time to the IPs it admits.
    pub to: String,
    /// Allowed ports; empty = any port.
    #[serde(default)]
    pub ports: Vec<u16>,
}

/// Default guest HTTP server port for a `server`-mode tab.
fn default_wasm_vm_port() -> u16 {
    8080
}

impl WasmVmManifest {
    /// Compile the `network` config into the host-side egress policy. Absent
    /// `network` = deny-all. Errors on an unknown preset, bad proto, or bad CIDR.
    fn compile_net_policy(&self) -> anyhow::Result<crate::worker::wasm_vm::net_policy::NetPolicy> {
        use crate::worker::wasm_vm::net_policy::{
            preset_rules, Ipv4Cidr, NameRule, NetPolicy, NetProto, NetRule,
        };
        let mut policy = NetPolicy::default();
        let Some(net) = &self.network else {
            return Ok(policy);
        };
        policy.allow_private = net.allow_private;
        policy.allow_all = net.allow_all;
        for p in &net.presets {
            let rules = preset_rules(p)
                .ok_or_else(|| anyhow::anyhow!("unknown wasm_vm.network preset '{p}'"))?;
            policy.rules.extend(rules);
        }
        for r in &net.egress {
            let proto = match r.proto.as_str() {
                "tcp" => NetProto::Tcp,
                "udp" => NetProto::Udp,
                other => return Err(anyhow::anyhow!("wasm_vm.network: bad proto '{other}' (tcp|udp)")),
            };
            // An address-shaped `to` (has a `/`, or is a bare IPv4) is a CIDR rule;
            // anything else is a hostname rule resolved at lookup time.
            if r.to.contains('/') || r.to.parse::<std::net::Ipv4Addr>().is_ok() {
                let cidr = Ipv4Cidr::parse(&r.to)
                    .map_err(|e| anyhow::anyhow!("wasm_vm.network egress 'to': {e}"))?;
                policy.rules.push(NetRule { proto, cidr, ports: r.ports.clone() });
            } else {
                let host = r.to.trim_end_matches('.').to_ascii_lowercase();
                if host.is_empty() {
                    return Err(anyhow::anyhow!("wasm_vm.network egress 'to' is empty"));
                }
                policy.name_rules.push(NameRule { proto, host, ports: r.ports.clone() });
            }
        }
        Ok(policy)
    }
}

/// Download a distro erofs over http(s). Runs on a dedicated thread so the
/// blocking client never starts a runtime inside the async one that calls
/// `load_image`. Bounded to cap host memory (the image is held in RAM), with a
/// request timeout so a dead host cannot wedge startup.
///
/// The URL is trusted operator config — the same trust tier as `wasm_vm.distro`
/// as a local path (which can already read any file the process can). It is not
/// guest- or tenant-controlled. An operator that exposes app configs to untrusted
/// parties must allowlist distro hosts before fetching (SSRF); it is not done here
/// because the feature's purpose is self-hosting (loopback/LAN/S3), which a
/// private-IP block would defeat.
/// URL reduced to `scheme://host/path` for logs — drops userinfo, query and
/// fragment, where a presigned-URL signature or credentials would live.
fn redact_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or(""), u.path()),
        Err(_) => "<distro url>".to_string(),
    }
}

fn download_distro(url: &str) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    const WASM_VM_DISTRO_DOWNLOAD_BYTES_MAX: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
    const WASM_VM_DISTRO_DOWNLOAD_TIMEOUT_SECS: u64 = 300;
    let url = url.to_string();
    std::thread::spawn(move || -> anyhow::Result<Vec<u8>> {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(WASM_VM_DISTRO_DOWNLOAD_TIMEOUT_SECS))
            .build()?;
        // `without_url()` keeps a presigned-S3 signature or userinfo out of the
        // error text (reqwest embeds the full URL in transport errors otherwise).
        let resp = client
            .get(&url)
            .send()
            .map_err(|e| anyhow::anyhow!("distro request failed: {}", e.without_url()))?
            .error_for_status()
            .map_err(|e| anyhow::anyhow!("distro returned an error status: {}", e.without_url()))?;
        // Read through a bounded reader so a body larger than the cap (or a lying
        // Content-Length) is refused instead of buffered whole — never trust the
        // declared length. `take` yields at most MAX+1 bytes; MAX+1 means over cap.
        let mut buf = Vec::new();
        resp.take(WASM_VM_DISTRO_DOWNLOAD_BYTES_MAX + 1)
            .read_to_end(&mut buf)
            .map_err(|e| anyhow::anyhow!("reading distro body: {e}"))?;
        if buf.len() as u64 > WASM_VM_DISTRO_DOWNLOAD_BYTES_MAX {
            return Err(anyhow::anyhow!(
                "distro exceeds the {WASM_VM_DISTRO_DOWNLOAD_BYTES_MAX}-byte cap"
            ));
        }
        Ok(buf)
    })
    .join()
    .map_err(|_| anyhow::anyhow!("distro download thread panicked"))?
}

impl WasmVmManifest {
    /// Append validation errors for this manifest: empty fields and path
    /// traversal, mirroring how entrypoint/sliver paths are checked.
    pub fn validate(&self, errors: &mut ValidationErrors) {
        for (label, value) in [("kernel", &self.kernel), ("bundle", &self.bundle)] {
            if value.is_empty() {
                errors.add(format!("wasm_vm.{label} path cannot be empty"));
            } else if value.contains("..") {
                errors.add(format!(
                    "wasm_vm.{label} path '{value}' contains '..' which is not allowed for security"
                ));
            }
        }
        if self.command.is_empty() {
            errors.add("wasm_vm.command cannot be empty");
        }
        if self.mode == crate::worker::WasmVmMode::Server && self.port == 0 {
            errors.add("wasm_vm.port must be non-zero in server mode");
        }
        if let Some(ms) = self.idle_tick_ms {
            if ms != 0 && ms < crate::worker::wasm_vm::WASM_VM_IDLE_TICK_MS_MIN {
                errors.add(format!(
                    "wasm_vm.idle_tick_ms {ms} is below the floor of {} ms (use 0 to disable)",
                    crate::worker::wasm_vm::WASM_VM_IDLE_TICK_MS_MIN
                ));
            }
        }
        if let Some(distro) = &self.distro {
            if distro.contains("..") {
                errors.add(format!(
                    "wasm_vm.distro path '{distro}' contains '..' which is not allowed for security"
                ));
            }
        }
        if let Some(snapshot) = &self.snapshot_path {
            if snapshot.contains("..") {
                errors.add(format!(
                    "wasm_vm.snapshot_path '{snapshot}' contains '..' which is not allowed for security"
                ));
            }
        }
    }

    /// Resolve the configured lifetime bounds, falling back to defaults for any
    /// field left unset. Only meaningful in server mode.
    fn lifetime(&self) -> crate::worker::WasmVmLifetime {
        let d = crate::worker::WasmVmLifetime::default();
        crate::worker::WasmVmLifetime {
            idle_timeout_secs: self.idle_timeout_secs.unwrap_or(d.idle_timeout_secs),
            max_lifetime_secs: self.max_lifetime_secs.unwrap_or(d.max_lifetime_secs),
            max_requests: self.max_requests.unwrap_or(d.max_requests),
        }
    }

    /// Load the kernel + bundle from disk into a runnable `WasmVmImage`.
    ///
    /// Relative paths resolve against `base_path`. `..` is rejected to prevent
    /// path traversal, and an empty file is an error (it could not boot).
    pub fn load_image(
        &self,
        base_path: Option<&std::path::Path>,
    ) -> anyhow::Result<crate::worker::WasmVmImage> {
        use anyhow::{anyhow, Context};

        for (label, value) in [("kernel", &self.kernel), ("bundle", &self.bundle)] {
            if value.is_empty() {
                return Err(anyhow!("wasm_vm.{label} path is empty"));
            }
            if value.contains("..") {
                return Err(anyhow!("wasm_vm.{label} path '{value}' contains '..'"));
            }
        }

        let resolve = |p: &str| -> std::path::PathBuf {
            match base_path {
                Some(base) if !std::path::Path::new(p).is_absolute() => base.join(p),
                _ => std::path::PathBuf::from(p),
            }
        };
        let kernel_path = resolve(&self.kernel);
        let bundle_path = resolve(&self.bundle);

        let kernel_wasm = std::fs::read(&kernel_path)
            .with_context(|| format!("reading wasm-vm kernel '{}'", kernel_path.display()))?;
        if kernel_wasm.is_empty() {
            return Err(anyhow!("wasm-vm kernel '{}' is empty", kernel_path.display()));
        }
        let bundle_js = std::fs::read_to_string(&bundle_path)
            .with_context(|| format!("reading wasm-vm bundle '{}'", bundle_path.display()))?;
        if bundle_js.is_empty() {
            return Err(anyhow!("wasm-vm bundle '{}' is empty", bundle_path.display()));
        }

        // `distro` is an http(s) URL (nano downloads the erofs once, here) or a
        // local erofs path. Either way the image ends up as in-memory bytes; the
        // wasm-vm isolate has no outbound fetch, so the download happens host-side.
        let distro_erofs = match &self.distro {
            Some(p) if p.is_empty() => None,
            Some(p) if p.starts_with("http://") || p.starts_with("https://") => {
                // Redact query/userinfo so a presigned-URL secret never lands in logs.
                let safe = redact_url(p);
                let bytes = download_distro(p)
                    .with_context(|| format!("downloading wasm-vm distro '{safe}'"))?;
                if bytes.is_empty() {
                    return Err(anyhow!("wasm-vm distro '{safe}' downloaded empty"));
                }
                Some(std::sync::Arc::new(bytes))
            }
            Some(p) => {
                if p.contains("..") {
                    return Err(anyhow!("wasm_vm.distro path '{p}' contains '..'"));
                }
                let distro_path = resolve(p);
                let bytes = std::fs::read(&distro_path)
                    .with_context(|| format!("reading wasm-vm distro '{}'", distro_path.display()))?;
                if bytes.is_empty() {
                    return Err(anyhow!("wasm-vm distro '{}' is empty", distro_path.display()));
                }
                Some(std::sync::Arc::new(bytes))
            }
            None => None,
        };

        Ok(crate::worker::WasmVmImage {
            kernel_wasm: std::sync::Arc::new(kernel_wasm),
            bundle_js: std::sync::Arc::new(bundle_js),
            distro_erofs,
            command: self.command.clone(),
            mode: self.mode,
            port: self.port,
            lifetime: self.lifetime(),
            console_enabled: self.console_enabled,
            console_allow_write: self.console_allow_write,
            eager_boot: self.eager_boot,
            // Normalize the "disabled" spellings (unset / 0) to None.
            idle_tick_ms: self.idle_tick_ms.filter(|&ms| ms != 0),
            snapshot_path: self.snapshot_path.as_ref().map(std::path::PathBuf::from),
            net_policy: self.compile_net_policy()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::WasmVmManifest;
    use crate::config::{validate_config, AppConfig, ValidationErrors};

    #[test]
    fn validate_rejects_empty_and_traversal() {
        let mut errors = ValidationErrors::new();
        WasmVmManifest {
            kernel: String::new(),
            bundle: "../escape.js".to_string(),
            command: String::new(),
            ..Default::default()
        }
        .validate(&mut errors);
        assert!(errors.errors.iter().any(|e| e.contains("wasm_vm.kernel")));
        assert!(errors.errors.iter().any(|e| e.contains("wasm_vm.bundle") && e.contains("..")));
        assert!(errors.errors.iter().any(|e| e.contains("wasm_vm.command")));
    }

    #[test]
    fn tab_app_is_exempt_from_entrypoint() {
        let json = r#"{"hostname":"tab.local","entrypoint":"",
            "wasm_vm":{"kernel":"k.wasm","bundle":"b.js","command":"echo hi"}}"#;
        let config: AppConfig = serde_json::from_str(json).expect("parse tab app");
        assert!(config.is_wasm_vm());
        // No base_path, so file-existence checks are skipped; the tab app must
        // validate despite an empty entrypoint.
        assert!(validate_config(&config, None).is_ok());
    }

    #[test]
    fn load_image_reads_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("k.wasm"), b"\x00asm_fake").unwrap();
        std::fs::write(dir.path().join("b.js"), "globalThis.createKernel=1;").unwrap();
        let manifest = WasmVmManifest {
            kernel: "k.wasm".to_string(),
            bundle: "b.js".to_string(),
            command: "echo hi".to_string(),
            ..Default::default()
        };
        let image = manifest.load_image(Some(dir.path())).expect("load image");
        assert_eq!(image.command, "echo hi");
        assert_eq!(image.kernel_wasm.len(), 9);
        assert!(!image.bundle_js.is_empty());
    }

    #[test]
    fn tab_app_gets_higher_resource_ceiling() {
        let json = r#"{"hostname":"tab.local","entrypoint":"",
            "wasm_vm":{"kernel":"k.wasm","bundle":"b.js","command":"echo hi"},
            "limits":{"memory_mb":512,"timeout_secs":60,"workers":1}}"#;
        let config: AppConfig = serde_json::from_str(json).expect("parse");
        // 512 MB / 60 s exceed the JS ceilings (256 / 30) but are valid for a tab.
        assert!(validate_config(&config, None).is_ok());
    }

    #[test]
    fn console_allows_multiple_workers() {
        // console_enabled with >1 worker is valid: each worker has its own console
        // hub, so an operator attaches to a specific worker (ATTACH <host> <idx> /
        // `worker console --worker N`) with no interleaving.
        for workers in [1, 2, 4] {
            let json = format!(
                r#"{{"hostname":"tab.local","entrypoint":"",
                "wasm_vm":{{"kernel":"k.wasm","bundle":"b.js","command":"echo hi","mode":"server","console_enabled":true}},
                "limits":{{"memory_mb":512,"timeout_secs":60,"workers":{workers}}}}}"#
            );
            let config: AppConfig = serde_json::from_str(&json).expect("parse");
            assert!(
                validate_config(&config, None).is_ok(),
                "console with {workers} worker(s) must validate"
            );
        }
    }

    #[test]
    fn idle_tick_ms_floor_enforced() {
        let tmpl = |tick: &str| {
            format!(
                r#"{{"hostname":"tab.local","entrypoint":"",
                "wasm_vm":{{"kernel":"k.wasm","bundle":"b.js","command":"echo hi","mode":"server","idle_tick_ms":{tick}}},
                "limits":{{"memory_mb":512,"timeout_secs":60,"workers":1}}}}"#
            )
        };
        // Below the floor is rejected.
        let config: AppConfig = serde_json::from_str(&tmpl("10")).expect("parse");
        let err = validate_config(&config, None).unwrap_err();
        assert!(
            err.errors.iter().any(|e| e.contains("idle_tick_ms") && e.contains("floor")),
            "expected idle_tick_ms floor error, got {:?}",
            err.errors
        );
        // 0 (disabled) and a value at/above the floor are valid.
        for ok in ["0", "100", "500"] {
            let config: AppConfig = serde_json::from_str(&tmpl(ok)).expect("parse");
            assert!(
                validate_config(&config, None).is_ok(),
                "idle_tick_ms={ok} must validate"
            );
        }
    }

    #[test]
    fn load_image_rejects_empty_kernel_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("k.wasm"), b"").unwrap();
        std::fs::write(dir.path().join("b.js"), "x").unwrap();
        let manifest = WasmVmManifest {
            kernel: "k.wasm".to_string(),
            bundle: "b.js".to_string(),
            command: "echo hi".to_string(),
            ..Default::default()
        };
        let err = manifest.load_image(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }
}
