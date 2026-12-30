//! Unified Application Source Types

use crate::sliver::UnpackedSliver;

/// How a tab guest is driven.
///
/// `Exec` boots a fresh guest per request, runs `command`, and returns its
/// stdout — correct for batch/exec workloads. `Server` keeps one guest resident
/// and turns each request into a `vm.fetch` against its in-VM HTTP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WasmVmMode {
    #[default]
    Exec,
    Server,
}

/// A tab worker's bootable image: the Linux-in-WASM kernel, the loader bundle
/// that defines `createKernel`, and the command the guest runs.
///
/// `kernel_wasm`/`bundle_js` are `Arc`-shared because the image is cloned per
/// worker and the kernel alone is ~12 MB — a deep copy per clone is not
/// acceptable.
#[derive(Clone)]
pub struct WasmVmImage {
    /// Raw unkernel module.
    pub kernel_wasm: std::sync::Arc<Vec<u8>>,
    /// Loader bundle; must define `globalThis.createKernel`.
    pub bundle_js: std::sync::Arc<String>,
    /// Optional distro image (an OCI/container rootfs as erofs). When set, the
    /// guest boots this read-only under an overlay root and runs its init,
    /// instead of the base shell. `None` keeps the base busybox shell.
    pub distro_erofs: Option<std::sync::Arc<Vec<u8>>>,
    /// Command the booted guest runs. In `Exec` mode it runs then powers off; in
    /// `Server` mode it starts the guest's HTTP server and stays resident.
    pub command: String,
    /// Execution model for this tab.
    pub mode: WasmVmMode,
    /// Guest HTTP server port reached by `vm.fetch` in `Server` mode.
    pub port: u16,
    /// Lifecycle bounds for a resident `Server`-mode guest (ignored for `Exec`).
    pub lifetime: crate::worker::wasm_vm::WasmVmLifetime,
    /// Whether an operator may attach a read-only console to this tab's resident
    /// guest (`Server` mode only). Default off: no console unless opted in.
    pub console_enabled: bool,
    /// Whether the console also forwards operator input to the guest stdin
    /// (`vm.write`). Root-equivalent; default off even when `console_enabled`.
    pub console_allow_write: bool,
    /// Boot the resident guest eagerly at pool startup instead of lazily on the
    /// first request (`Server` mode only), trading idle cost for no cold start.
    pub eager_boot: bool,
    /// When `Some(ms)`, pump the resident guest every `ms` even with no request or
    /// console (`Server` mode). `None` keeps the guest frozen between requests.
    /// Each tick pumps a burst bounded by `WASM_VM_IDLE_TICK_PUMP_MS`; at that
    /// bound it advances runnable guest work but not reliably guest timer/`sleep`
    /// jobs ("keep warm", not a cron scheduler).
    pub idle_tick_ms: Option<u64>,
    /// When `Some`, the snapshot file for restore-on-boot (`Server` mode): restore
    /// from it if present, else worker 0 captures one after the first request. See
    /// `config::WasmVmManifest::snapshot_path`.
    pub snapshot_path: Option<std::path::PathBuf>,
    /// Guest egress policy (the "security group"). Default is deny-all — the guest
    /// has no outbound network unless the manifest's `network` opens rules.
    pub net_policy: crate::worker::wasm_vm::net_policy::NetPolicy,
}

impl WasmVmImage {
    /// Give the guest its outbound policy, and the placeholders for its secrets as
    /// environment variables of the command it runs.
    pub fn set_outbound(&mut self, outbound: std::sync::Arc<crate::outbound::Outbound>) {
        // Names are checked to be plain identifiers and placeholders are hex, so
        // neither can break out of the shell line.
        let exports: String = outbound
            .placeholders()
            .map(|(name, placeholder)| format!("export {name}={placeholder}; "))
            .collect();
        self.command = format!("{exports}{}", self.command);
        self.net_policy = crate::worker::wasm_vm::net_policy::NetPolicy::from_outbound(outbound);
    }
}

impl std::fmt::Debug for WasmVmImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the multi-MB payloads — report their sizes instead.
        f.debug_struct("WasmVmImage")
            .field("kernel_wasm_bytes", &self.kernel_wasm.len())
            .field("bundle_js_bytes", &self.bundle_js.len())
            .field("command", &self.command)
            .field("snapshot_path", &self.snapshot_path)
            .field("net_egress_rules", &self.net_policy.rules.len())
            .field("net_name_rules", &self.net_policy.name_rules.len())
            .field("net_allow_all", &self.net_policy.allow_all)
            .finish()
    }
}

/// Source of application code for worker initialization.
#[derive(Debug, Clone)]
pub enum AppSource {
    /// Load JS/WASM from a filesystem path.
    Entrypoint { path: String },

    /// Load from a sliver (VFS-first, no heap snapshot).
    Sliver { data: UnpackedSliver },

    /// Static file serving — no V8 isolate created.
    Static { root: String },

    /// Boot a Linux-in-WASM guest. Served by `WasmVmPool`, never the JS
    /// `WorkerPool` — the same split `Static` uses for its own pool.
    WasmVm { image: WasmVmImage },
}

impl AppSource {
    pub fn entrypoint(path: impl Into<String>) -> Self {
        Self::Entrypoint { path: path.into() }
    }

    pub fn sliver(data: UnpackedSliver) -> Self {
        Self::Sliver { data }
    }

    pub fn static_site(root: impl Into<String>) -> Self {
        Self::Static { root: root.into() }
    }

    pub fn wasm_vm(image: WasmVmImage) -> Self {
        Self::WasmVm { image }
    }

    /// Whether the JS `WorkerPool` must create an isolate for this source.
    ///
    /// `Tab` is deliberately excluded: it owns its isolate inside `WasmVmPool`, not
    /// the JS worker pool.
    pub fn needs_isolate(&self) -> bool {
        matches!(self, Self::Entrypoint { .. } | Self::Sliver { .. })
    }

    pub fn is_wasm_vm(&self) -> bool {
        matches!(self, Self::WasmVm { .. })
    }

    pub fn tab_image(&self) -> Option<&WasmVmImage> {
        match self {
            Self::WasmVm { image } => Some(image),
            _ => None,
        }
    }

    pub fn is_entrypoint(&self) -> bool {
        matches!(self, Self::Entrypoint { .. })
    }
    pub fn is_sliver(&self) -> bool {
        matches!(self, Self::Sliver { .. })
    }
    pub fn is_static(&self) -> bool {
        matches!(self, Self::Static { .. })
    }

    pub fn entrypoint_path(&self) -> Option<&str> {
        match self {
            Self::Entrypoint { path } => Some(path),
            _ => None,
        }
    }

    pub fn sliver_data(&self) -> Option<&UnpackedSliver> {
        match self {
            Self::Sliver { data } => Some(data),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entrypoint_creation() {
        let source = AppSource::entrypoint("./app.js");
        assert!(source.is_entrypoint());
        assert!(!source.is_sliver());
        assert_eq!(source.entrypoint_path(), Some("./app.js"));
    }

    #[test]
    fn test_static_creation() {
        let source = AppSource::static_site("./static");
        assert!(source.is_static());
        assert!(!source.needs_isolate());
    }
}
