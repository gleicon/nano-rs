//! Tab (Linux-in-WASM) app manifest: parsing, validation, and image loading.
//!
//! Split out of the main config module so the tab-specific declarative spec
//! lives in one place. Gated with the rest of the feature at the `mod wasm_vm`
//! declaration, so no per-item `#[cfg(feature = "wasm-vm")]` is needed here.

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
}

/// Default guest HTTP server port for a `server`-mode tab.
fn default_wasm_vm_port() -> u16 {
    8080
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
        if let Some(distro) = &self.distro {
            if distro.contains("..") {
                errors.add(format!(
                    "wasm_vm.distro path '{distro}' contains '..' which is not allowed for security"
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

        let distro_erofs = match &self.distro {
            Some(p) if !p.is_empty() => {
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
            _ => None,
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
    fn console_requires_single_worker() {
        // console_enabled with >1 worker is rejected (the console fans in/out per
        // pool, so multiple guests would interleave ambiguously).
        let many = r#"{"hostname":"tab.local","entrypoint":"",
            "wasm_vm":{"kernel":"k.wasm","bundle":"b.js","command":"echo hi","mode":"server","console_enabled":true},
            "limits":{"memory_mb":512,"timeout_secs":60,"workers":2}}"#;
        let config: AppConfig = serde_json::from_str(many).expect("parse");
        let err = validate_config(&config, None).unwrap_err();
        assert!(
            err.errors.iter().any(|e| e.contains("console_enabled requires limits.workers = 1")),
            "expected console/workers error, got {:?}",
            err.errors
        );

        // The same manifest with one worker validates.
        let one = r#"{"hostname":"tab.local","entrypoint":"",
            "wasm_vm":{"kernel":"k.wasm","bundle":"b.js","command":"echo hi","mode":"server","console_enabled":true},
            "limits":{"memory_mb":512,"timeout_secs":60,"workers":1}}"#;
        let config: AppConfig = serde_json::from_str(one).expect("parse");
        assert!(validate_config(&config, None).is_ok());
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
